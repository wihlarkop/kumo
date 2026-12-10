use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use rand::Rng;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};

use crate::{
    frontier::{DeadLetterReason, Frontier, FrontierLease, FrontierLeaseId},
    request::{CrawlRequest, FrontierRequest},
};

use super::{fingerprint::FingerprintPolicy, policy::PolitenessPolicy};

const MANAGED_RESCAN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct DomainState {
    in_flight: usize,
    next_available_at: Option<Instant>,
    robots_delay: Option<Duration>,
    managed: Option<ManagedHost>,
}

struct DomainAdmissions {
    policy: PolitenessPolicy,
    domains: Mutex<HashMap<String, DomainState>>,
    managed_wake: Arc<Notify>,
    managed_revision: AtomicU64,
}

pub struct CrawlScheduler {
    frontier: Arc<dyn Frontier>,
    fingerprint_policy: FingerprintPolicy,
    admissions: Arc<DomainAdmissions>,
    deferrals: Mutex<Deferrals>,
}

/// Owns one hostname reservation. Explicit finish applies the usual cooldown.
/// Dropping an abandoned reservation only returns in-flight capacity.
pub(crate) struct AdmissionTicket {
    reservation: Option<(Arc<DomainAdmissions>, String)>,
}

impl AdmissionTicket {
    pub(crate) fn finish(mut self) {
        if let Some((admissions, domain)) = self.reservation.take() {
            admissions.finish(&domain);
        }
    }
}

impl Drop for AdmissionTicket {
    fn drop(&mut self) {
        if let Some((admissions, domain)) = &self.reservation {
            let mut domains = admissions.domains.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = domains.get_mut(domain) {
                state.in_flight = state.in_flight.saturating_sub(1);
            }
        }
    }
}

pub(crate) enum ScheduledRequest {
    // Keep the backend's actual optional expiry alongside its lease ID and request.
    Leased(FrontierLease),
    Unleased(FrontierRequest),
}

impl ScheduledRequest {
    pub(crate) fn queued(&self) -> &FrontierRequest {
        match self {
            Self::Leased(lease) => lease.request(),
            Self::Unleased(queued) => queued,
        }
    }

    pub(crate) fn expires_at(&self) -> Option<SystemTime> {
        match self {
            Self::Leased(lease) => lease.expires_at(),
            Self::Unleased(_) => None,
        }
    }

    fn lease_id(&self) -> Option<&FrontierLeaseId> {
        match self {
            Self::Leased(lease) => Some(lease.id()),
            Self::Unleased(_) => None,
        }
    }

    fn into_request(self) -> FrontierRequest {
        match self {
            Self::Leased(lease) => lease.into_request(),
            Self::Unleased(queued) => queued,
        }
    }
}

pub(crate) struct AdmittedRequest {
    pub(crate) scheduled: ScheduledRequest,
    pub(crate) admission: InitialAdmission,
}

impl AdmittedRequest {
    fn into_legacy_request(mut self) -> FrontierRequest {
        // Public polling hands the reservation to the caller's matching finish call.
        if let InitialAdmission::Legacy(admission) = &mut self.admission {
            admission.reservation = None;
        }
        self.scheduled.into_request()
    }
}

pub(crate) enum SchedulerPoll {
    Ready(Box<AdmittedRequest>),
    Pending(Duration),
    Empty,
}

enum CandidateState {
    Ready(InitialAdmission),
    Pending(Duration),
    HostPending(Duration),
}

enum CandidateCleanup {
    Released,
    NonLeasedRequeuedClean,
    NonLeasedHealthStillLatched(crate::error::KumoError),
    ReleaseFailed(crate::error::KumoError),
}

fn delay_with_jitter(base: Duration, jitter: Option<Duration>) -> Duration {
    let Some(jitter) = jitter else {
        return base;
    };
    if jitter.is_zero() {
        return base;
    }

    let extra = rand::rng().random_range(Duration::ZERO..=jitter);
    base.saturating_add(extra)
}

fn domain_state_mut<'a>(
    domains: &'a mut HashMap<String, DomainState>,
    domain: &str,
) -> &'a mut DomainState {
    if !domains.contains_key(domain) {
        domains.insert(domain.to_string(), DomainState::default());
    }
    domains
        .get_mut(domain)
        .expect("domain state was inserted before lookup")
}

impl CrawlScheduler {
    pub fn new(frontier: impl Frontier + 'static, policy: PolitenessPolicy) -> Self {
        Self::from_arc(Arc::new(frontier), policy)
    }

    pub fn from_arc(frontier: Arc<dyn Frontier>, policy: PolitenessPolicy) -> Self {
        Self::from_arc_with_managed_wake(frontier, policy, Arc::new(Notify::new()))
    }

    pub(crate) fn from_arc_with_managed_wake(
        frontier: Arc<dyn Frontier>,
        policy: PolitenessPolicy,
        managed_wake: Arc<Notify>,
    ) -> Self {
        Self {
            frontier,
            fingerprint_policy: FingerprintPolicy::default(),
            admissions: Arc::new(DomainAdmissions {
                policy,
                domains: Mutex::new(HashMap::new()),
                managed_wake,
                managed_revision: AtomicU64::new(0),
            }),
            deferrals: Mutex::new(Deferrals::default()),
        }
    }

    pub fn with_fingerprint_policy(mut self, policy: FingerprintPolicy) -> Self {
        self.fingerprint_policy = policy;
        self
    }

    pub async fn push_request(&self, request: CrawlRequest, depth: usize) -> bool {
        let pushed = self
            .frontier
            .push_request(self.apply_fingerprint(request), depth)
            .await;
        if pushed {
            self.deferrals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .scan_after = None;
        }
        pushed
    }

    pub async fn push_request_force(&self, queued: FrontierRequest) {
        self.frontier.push_request_force(queued).await;
        self.deferrals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scan_after = None;
    }

    pub async fn is_empty(&self) -> bool {
        self.frontier.is_empty().await
    }

    pub async fn flush(&self) -> Result<(), crate::error::KumoError> {
        self.frontier.flush().await?;
        self.frontier.check_health().await
    }

    pub(crate) async fn try_is_empty(&self) -> Result<bool, crate::error::KumoError> {
        let empty = self.frontier.is_empty().await;
        self.frontier.check_health().await?;
        Ok(empty)
    }

    pub(crate) async fn check_health(&self) -> Result<(), crate::error::KumoError> {
        self.frontier.check_health().await
    }

    pub async fn try_next_ready(&self) -> Option<FrontierRequest> {
        match self.poll_next(false).await {
            Ok(SchedulerPoll::Ready(admitted)) => Some(admitted.into_legacy_request()),
            Ok(SchedulerPoll::Pending(_) | SchedulerPoll::Empty) => None,
            Err(err) => {
                tracing::error!(
                    target: crate::logging::target::CRAWL,
                    event = "scheduler.poll_failed",
                    error = %err,
                    error_kind = err.kind().as_str(),
                    "scheduler poll failed in try_next_ready"
                );
                None
            }
        }
    }

    pub(crate) async fn poll_ready(
        &self,
        managed: bool,
    ) -> Result<SchedulerPoll, crate::error::KumoError> {
        self.poll_next(managed).await
    }

    pub(crate) fn managed_wake(&self) -> &Notify {
        &self.admissions.managed_wake
    }

    pub(crate) fn defer(
        &self,
        scheduled: &ScheduledRequest,
        delay: Duration,
        reason: &'static str,
    ) {
        tracing::debug!(target: crate::logging::target::CRAWL, event = "scheduler.request_deferred",
            reason, delay_ms = delay.as_millis(), "managed request deferred");
        self.deferrals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(scheduled.queued().request().url(), delay);
    }

    pub(crate) async fn return_deferred(
        &self,
        scheduled: &ScheduledRequest,
    ) -> Result<bool, crate::error::KumoError> {
        if scheduled
            .expires_at()
            .is_some_and(|expiry| expiry <= SystemTime::now())
        {
            // The frontier owns recovery once the backend expiry has passed.
            self.frontier.check_health().await?;
            return Ok(false);
        }
        if scheduled.lease_id().is_some() {
            self.release(scheduled).await?;
        } else {
            self.frontier
                .push_request_force(scheduled.queued().clone())
                .await;
        }
        self.frontier.check_health().await?;
        Ok(true)
    }

    pub async fn next_ready(&self) -> Option<FrontierRequest> {
        loop {
            match self.poll_next(false).await {
                Ok(SchedulerPoll::Ready(admitted)) => return Some(admitted.into_legacy_request()),
                Ok(SchedulerPoll::Pending(wait)) => tokio::time::sleep(wait).await,
                Ok(SchedulerPoll::Empty) => return None,
                Err(err) => {
                    tracing::error!(
                        target: crate::logging::target::CRAWL,
                        event = "scheduler.poll_failed",
                        error = %err,
                        error_kind = err.kind().as_str(),
                        "scheduler poll failed in next_ready"
                    );
                    return None;
                }
            }
        }
    }

    pub async fn finish(&self, queued: &FrontierRequest) {
        if let Some(domain) = queued.request().domain_key() {
            self.admissions.finish(domain);
        }
    }

    pub(crate) async fn ack(
        &self,
        scheduled: &ScheduledRequest,
    ) -> Result<(), crate::error::KumoError> {
        if let Some(lease_id) = scheduled.lease_id() {
            self.frontier.ack_lease(lease_id).await?;
        }
        Ok(())
    }

    pub(crate) async fn release(
        &self,
        scheduled: &ScheduledRequest,
    ) -> Result<(), crate::error::KumoError> {
        if let Some(lease_id) = scheduled.lease_id() {
            self.frontier.release_lease(lease_id).await?;
        }
        Ok(())
    }

    pub(crate) async fn dead_letter(
        &self,
        scheduled: &ScheduledRequest,
        reason: DeadLetterReason,
    ) -> Result<(), crate::error::KumoError> {
        if let Some(lease_id) = scheduled.lease_id() {
            self.frontier.dead_letter(lease_id, reason).await?;
        }
        Ok(())
    }

    pub async fn observe_robots_crawl_delay(&self, url: &str, delay: Duration) {
        let request = CrawlRequest::get(url);
        self.observe_request_robots_crawl_delay(&request, delay)
            .await;
    }

    pub(crate) async fn observe_request_robots_crawl_delay(
        &self,
        request: &CrawlRequest,
        delay: Duration,
    ) {
        let Some(domain) = request.domain_key() else {
            return;
        };

        let mut domains = self
            .admissions
            .domains
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let state = domain_state_mut(&mut domains, domain);
        state.robots_delay = Some(delay);
    }

    async fn poll_next(&self, managed: bool) -> Result<SchedulerPoll, crate::error::KumoError> {
        self.frontier.check_health().await?;
        let managed_revision = managed.then(|| self.admissions.managed_revision());
        if let Some(revision) = managed_revision {
            let scan_after = self
                .deferrals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .scan_after;
            if let Some(scan) = scan_after
                && scan.host_revision.is_none_or(|cached| cached == revision)
            {
                let wait = scan.delay.remaining(Instant::now());
                if !wait.is_zero() {
                    return Ok(SchedulerPoll::Pending(wait));
                }
            }
        }

        let queued_len = self.frontier.len().await;
        self.frontier.check_health().await?;

        if queued_len == 0 {
            let delay = self.frontier.next_ready_delay().await;
            self.frontier.check_health().await?;
            return Ok(delay.map_or(SchedulerPoll::Empty, SchedulerPoll::Pending));
        }

        let mut deferred = Vec::new();
        let mut shortest_wait: Option<Duration> = None;
        let mut host_pending = false;

        for _ in 0..queued_len {
            let scheduled = match self.next_candidate().await {
                Ok(Some(scheduled)) => scheduled,
                Ok(None) => break,
                Err(primary_err) => {
                    if let Err(cleanup_err) = self.requeue_deferred_items(deferred).await {
                        tracing::warn!(
                            target: crate::logging::target::CRAWL,
                            event = "scheduler.requeue_deferred_failed",
                            error = %cleanup_err,
                            error_kind = cleanup_err.kind().as_str(),
                            "deferred candidate cleanup reported an error or retained latch after frontier candidate failure"
                        );
                    }
                    return Err(primary_err);
                }
            };

            let wait = match self.classify_candidate(scheduled.queued(), managed) {
                CandidateState::Ready(admission) => {
                    if let Err(primary_err) = self.requeue_deferred_healthy(deferred).await {
                        drop(admission);
                        self.cleanup_candidate_once(scheduled, "ready_after_deferred_error")
                            .await;
                        return Err(primary_err);
                    }
                    return Ok(SchedulerPoll::Ready(Box::new(AdmittedRequest {
                        scheduled,
                        admission,
                    })));
                }
                CandidateState::Pending(wait) => wait,
                CandidateState::HostPending(wait) => {
                    host_pending = true;
                    wait
                }
            };
            shortest_wait = Some(shortest_wait.map_or(wait, |current| current.min(wait)));
            deferred.push(scheduled);
        }

        self.requeue_deferred_healthy(deferred).await?;

        if let Some(wait) = shortest_wait {
            let wait = if managed {
                // Avoid cycling through leased deferred work on each unrelated join.
                // Periodic rescans leave room for other frontier workers to enqueue.
                let wait = wait.min(MANAGED_RESCAN_INTERVAL);
                // Use the revision from before the scan so a readiness change
                // during frontier I/O can invalidate this result immediately.
                let scan = ScanDelay {
                    delay: Delay::new(Instant::now(), wait),
                    host_revision: managed_revision.filter(|_| host_pending),
                };
                self.deferrals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .scan_after = Some(scan);
                wait
            } else {
                wait
            };
            Ok(SchedulerPoll::Pending(wait))
        } else {
            let delay = self.frontier.next_ready_delay().await;
            self.frontier.check_health().await?;
            Ok(delay.map_or(SchedulerPoll::Empty, SchedulerPoll::Pending))
        }
    }

    async fn next_candidate(&self) -> Result<Option<ScheduledRequest>, crate::error::KumoError> {
        if self.frontier.supports_leases() {
            let Some(lease) = self
                .frontier
                .try_lease_request(Duration::from_secs(300))
                .await?
            else {
                self.frontier.check_health().await?;
                return Ok(None);
            };
            let scheduled = ScheduledRequest::Leased(lease);
            if let Err(primary_err) = self.frontier.check_health().await {
                self.cleanup_candidate_once(scheduled, "late_health_leased")
                    .await;
                return Err(primary_err);
            }
            Ok(Some(scheduled))
        } else {
            let Some(queued) = self.frontier.pop_request().await else {
                self.frontier.check_health().await?;
                return Ok(None);
            };
            if let Err(primary_err) = self.frontier.check_health().await {
                self.cleanup_candidate_once(
                    ScheduledRequest::Unleased(queued),
                    "late_health_non_leased",
                )
                .await;
                return Err(primary_err);
            }
            Ok(Some(ScheduledRequest::Unleased(queued)))
        }
    }

    async fn return_candidate_once(&self, scheduled: ScheduledRequest) -> CandidateCleanup {
        if scheduled.lease_id().is_some() {
            match self.release(&scheduled).await {
                Ok(()) => {
                    // Inspect health after a confirmed release without implying
                    // the release itself failed or replaying it.
                    let _ = self.frontier.check_health().await;
                    CandidateCleanup::Released
                }
                Err(err) => CandidateCleanup::ReleaseFailed(err),
            }
        } else {
            self.frontier
                .push_request_force(scheduled.into_request())
                .await;
            match self.frontier.check_health().await {
                Ok(()) => CandidateCleanup::NonLeasedRequeuedClean,
                Err(err) => CandidateCleanup::NonLeasedHealthStillLatched(err),
            }
        }
    }

    async fn cleanup_candidate_once(&self, scheduled: ScheduledRequest, phase: &'static str) {
        match self.return_candidate_once(scheduled).await {
            CandidateCleanup::Released | CandidateCleanup::NonLeasedRequeuedClean => {}
            CandidateCleanup::ReleaseFailed(cleanup_err) => {
                tracing::warn!(
                    target: crate::logging::target::CRAWL,
                    event = "scheduler.candidate_release_failed",
                    phase,
                    error = %cleanup_err,
                    error_kind = cleanup_err.kind().as_str(),
                    "failed to release leased candidate during error cleanup"
                );
            }
            CandidateCleanup::NonLeasedHealthStillLatched(latch_err) => {
                tracing::warn!(
                    target: crate::logging::target::CRAWL,
                    event = "scheduler.candidate_requeue_unverified",
                    phase,
                    error = %latch_err,
                    error_kind = latch_err.kind().as_str(),
                    "attempted single non-leased requeue during error cleanup; frontier health remains latched (cleanup outcome unverified against retained latch)"
                );
            }
        }
    }

    async fn requeue_deferred_items(
        &self,
        deferred: Vec<ScheduledRequest>,
    ) -> Result<(), crate::error::KumoError> {
        let mut first_error: Option<crate::error::KumoError> = None;

        for scheduled in deferred {
            match self.return_candidate_once(scheduled).await {
                CandidateCleanup::Released | CandidateCleanup::NonLeasedRequeuedClean => {}
                CandidateCleanup::ReleaseFailed(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    } else {
                        tracing::warn!(
                            target: crate::logging::target::CRAWL,
                            event = "scheduler.requeue_deferred_release_failed",
                            error = %err,
                            error_kind = err.kind().as_str(),
                            "secondary lease release failure while returning deferred candidate to frontier"
                        );
                    }
                }
                CandidateCleanup::NonLeasedHealthStillLatched(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    } else {
                        tracing::warn!(
                            target: crate::logging::target::CRAWL,
                            event = "scheduler.requeue_deferred_unverified",
                            error = %err,
                            error_kind = err.kind().as_str(),
                            "attempted single non-leased deferred requeue; frontier health remains latched (cleanup outcome unverified against retained latch)"
                        );
                    }
                }
            }
        }

        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn requeue_deferred_healthy(
        &self,
        deferred: Vec<ScheduledRequest>,
    ) -> Result<(), crate::error::KumoError> {
        self.requeue_deferred_items(deferred).await?;
        self.frontier.check_health().await
    }

    fn classify_candidate(&self, queued: &FrontierRequest, managed: bool) -> CandidateState {
        if let Some(scheduled_at) = queued.scheduled_at()
            && let Ok(wait) = scheduled_at.duration_since(std::time::SystemTime::now())
        {
            return CandidateState::Pending(wait);
        }

        if managed {
            let wait = self
                .deferrals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remaining(queued.request().url());
            return wait.map_or_else(
                || {
                    self.admissions
                        .try_admit_managed(queued.request().domain_key())
                },
                CandidateState::Pending,
            );
        }
        let Some(domain) = queued.request().domain_key() else {
            return CandidateState::Ready(InitialAdmission::None);
        };
        self.admissions.try_admit(domain)
    }

    fn apply_fingerprint(&self, request: CrawlRequest) -> CrawlRequest {
        if request.dont_filter_enabled() {
            return request;
        }

        let key = request
            .parsed_url()
            .and_then(|url| self.fingerprint_policy.fingerprint_parsed(url).ok())
            .unwrap_or_else(|| request.url().to_string());
        request.with_dedup_key(key)
    }
}

impl DomainAdmissions {
    fn managed_revision(&self) -> u64 {
        self.managed_revision.load(Ordering::Acquire)
    }

    fn wake_managed(&self) {
        self.managed_revision.fetch_add(1, Ordering::Release);
        self.managed_wake.notify_one();
    }

    fn try_admit_managed(self: &Arc<Self>, domain: Option<&str>) -> CandidateState {
        if let Some(domain) = domain {
            let mut domains = self.domains.lock().unwrap_or_else(|e| e.into_inner());
            let state = domain_state_mut(&mut domains, domain);
            let host = state.managed.get_or_insert_with(ManagedHost::default);
            if host.preparing > 0 || state.in_flight >= self.policy.policy_for(domain).concurrency()
            {
                return CandidateState::HostPending(MANAGED_RESCAN_INTERVAL);
            }
            let wait = host.wait(Duration::ZERO, Instant::now());
            if !wait.is_zero() {
                return CandidateState::HostPending(wait);
            }
            // Only one unresolved initial candidate per hostname. Active sends
            // can still fill the configured host capacity when there is no delay.
            host.preparing += 1;
        }
        CandidateState::Ready(InitialAdmission::Managed(ManagedAdmission {
            admissions: self.clone(),
            initial_domain: domain.map(str::to_owned),
        }))
    }

    fn finish_preparing(&self, domain: &str) {
        let ready = {
            let mut domains = self.domains.lock().unwrap_or_else(|e| e.into_inner());
            let state = domain_state_mut(&mut domains, domain);
            let host = state.managed.as_mut().expect("managed host exists");
            host.preparing -= 1;
            host.preparing == 0 && state.in_flight < self.policy.policy_for(domain).concurrency()
        };
        if ready {
            self.wake_managed();
        }
    }

    fn try_admit(self: &Arc<Self>, domain: &str) -> CandidateState {
        let mut domains = self.domains.lock().unwrap_or_else(|e| e.into_inner());
        let state = domain_state_mut(&mut domains, domain);
        if state.in_flight >= self.policy.policy_for(domain).concurrency() {
            return CandidateState::Pending(Duration::from_millis(10));
        }
        if let Some(wait) = state
            .next_available_at
            .and_then(|next| next.checked_duration_since(Instant::now()))
        {
            return CandidateState::Pending(wait);
        }

        state.in_flight += 1;
        CandidateState::Ready(InitialAdmission::Legacy(AdmissionTicket {
            reservation: Some((Arc::clone(self), domain.to_owned())),
        }))
    }

    fn finish(&self, domain: &str) {
        let mut domains = self.domains.lock().unwrap_or_else(|e| e.into_inner());
        let state = domain_state_mut(&mut domains, domain);
        state.in_flight = state.in_flight.saturating_sub(1);
        let policy_delay = self.policy.policy_for(domain).delay();
        let robots_delay = if self.policy.respects_robots_crawl_delay() {
            state.robots_delay
        } else {
            None
        };
        if let Some(delay) = [policy_delay, robots_delay].into_iter().flatten().max() {
            let delay = delay_with_jitter(delay, self.policy.jitter_range());
            state.next_available_at = Some(Instant::now() + delay);
        }
    }
}

#[derive(Clone, Copy)]
struct Delay {
    start: Instant,
    duration: Duration,
}

impl Delay {
    fn new(start: Instant, duration: Duration) -> Self {
        Self { start, duration }
    }

    fn remaining(self, now: Instant) -> Duration {
        self.duration
            .saturating_sub(now.saturating_duration_since(self.start))
    }

    fn extend(slot: &mut Option<Self>, now: Instant, duration: Duration) {
        if slot.is_none_or(|previous| previous.remaining(now) < duration) {
            *slot = Some(Self::new(now, duration));
        }
    }
}

#[derive(Clone, Copy)]
struct ScanDelay {
    delay: Delay,
    host_revision: Option<u64>,
}

#[derive(Default)]
struct Deferrals {
    requests: HashMap<String, Delay>,
    overflow: Option<Delay>,
    scan_after: Option<ScanDelay>,
}

impl Deferrals {
    fn insert(&mut self, url: &str, delay: Duration) {
        const MAX_DEFERRED_REQUESTS: usize = 4096;
        let now = Instant::now();
        if let Some(existing) = self.requests.get_mut(url) {
            if existing.remaining(now) < delay {
                *existing = Delay::new(now, delay);
            }
            return;
        }
        if self.requests.len() >= MAX_DEFERRED_REQUESTS {
            self.requests.retain(|_, due| !due.remaining(now).is_zero());
        }
        if self.requests.len() < MAX_DEFERRED_REQUESTS {
            self.requests.insert(url.to_owned(), Delay::new(now, delay));
        } else {
            // Fall back to a spider-wide pause rather than evict a live delay.
            Delay::extend(&mut self.overflow, now, delay);
        }
    }

    fn remaining(&mut self, url: &str) -> Option<Duration> {
        let now = Instant::now();
        let request = self
            .requests
            .get(url)
            .map_or(Duration::ZERO, |due| due.remaining(now));
        if request.is_zero() {
            self.requests.remove(url);
        }
        let overflow = self
            .overflow
            .map_or(Duration::ZERO, |due| due.remaining(now));
        let wait = request.max(overflow);
        (!wait.is_zero()).then_some(wait)
    }
}

#[derive(Default)]
struct ManagedHost {
    preparing: usize,
    turn: Arc<AsyncMutex<()>>,
    changed: Arc<Notify>,
    last_activity: Option<Instant>,
    cooldown: Option<Delay>,
}

impl ManagedHost {
    fn record_activity(&mut self, delay: Duration) {
        let now = Instant::now();
        self.last_activity = Some(now);
        Delay::extend(&mut self.cooldown, now, delay);
    }

    fn wait(&self, delay: Duration, now: Instant) -> Duration {
        let existing = self
            .cooldown
            .map_or(Duration::ZERO, |due| due.remaining(now));
        let current = self
            .last_activity
            .map_or(Duration::ZERO, |at| Delay::new(at, delay).remaining(now));
        existing.max(current)
    }
}

#[derive(Default)]
pub(crate) enum InitialAdmission {
    #[default]
    None,
    Legacy(AdmissionTicket),
    Managed(ManagedAdmission),
}

impl InitialAdmission {
    pub(crate) fn take_managed(&mut self) -> Option<ManagedAdmission> {
        match self {
            Self::Managed(_) => {
                let Self::Managed(admission) = std::mem::take(self) else {
                    unreachable!()
                };
                Some(admission)
            }
            Self::None | Self::Legacy(_) => None,
        }
    }

    pub(crate) fn finish(self) {
        if let Self::Legacy(ticket) = self {
            ticket.finish();
        }
    }
}

/// Holds initial readiness accounting across request middleware. A hop
/// converts it to destination accounting before awaiting robots or admission.
pub(crate) struct ManagedAdmission {
    admissions: Arc<DomainAdmissions>,
    initial_domain: Option<String>,
}

impl ManagedAdmission {
    pub(crate) fn begin_hop<'a>(&'a mut self, domain: &'a str) -> ManagedHop<'a> {
        let initial = self.initial_domain.take();
        if initial.as_deref() != Some(domain) {
            {
                let mut domains = self
                    .admissions
                    .domains
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let host = domain_state_mut(&mut domains, domain)
                    .managed
                    .get_or_insert_with(ManagedHost::default);
                host.preparing += 1;
            }
            if let Some(initial) = initial {
                self.admissions.finish_preparing(&initial);
            }
        }
        ManagedHop {
            admissions: &self.admissions,
            domain,
        }
    }
}

impl Drop for ManagedAdmission {
    fn drop(&mut self) {
        if let Some(domain) = &self.initial_domain {
            self.admissions.finish_preparing(domain);
        }
    }
}

pub(crate) struct ManagedHop<'a> {
    admissions: &'a Arc<DomainAdmissions>,
    domain: &'a str,
}

impl ManagedHop<'_> {
    pub(crate) async fn acquire(&self, robots_delay: Option<Duration>) -> HopPermit {
        let domain = self.domain;
        let admissions = self.admissions;
        let (turn, changed) = {
            let mut domains = admissions.domains.lock().unwrap_or_else(|e| e.into_inner());
            let host = domain_state_mut(&mut domains, domain)
                .managed
                .as_ref()
                .expect("managed host exists");
            (host.turn.clone(), host.changed.clone())
        };
        // The FIFO turn is independent of in-flight capacity. Waiters can be
        // cancelled before admission and never block while holding a permit.
        let (turn, mut waited) = match turn.clone().try_lock_owned() {
            Ok(guard) => (guard, false),
            Err(_) => (turn.lock_owned().await, true),
        };
        let policy = admissions.policy.policy_for(domain);
        let robots_delay = robots_delay.filter(|_| admissions.policy.respects_robots_crawl_delay());
        let base_delay = policy.delay().into_iter().chain(robots_delay).max();
        let delay = base_delay.map_or(Duration::ZERO, |base| {
            delay_with_jitter(base, admissions.policy.jitter_range())
        });

        loop {
            let notification = changed.notified();
            let wait = {
                let mut domains = admissions.domains.lock().unwrap_or_else(|e| e.into_inner());
                let state = domain_state_mut(&mut domains, domain);
                if state.in_flight >= policy.concurrency() {
                    None
                } else {
                    let wait = state
                        .managed
                        .as_ref()
                        .expect("managed host exists")
                        .wait(delay, Instant::now());
                    if wait.is_zero() {
                        state.in_flight += 1;
                        return HopPermit {
                            admissions: Arc::clone(admissions),
                            domain: domain.to_owned(),
                            changed: changed.clone(),
                            turn: Some(turn),
                            delay,
                            waited,
                        };
                    }
                    Some(wait)
                }
            };

            waited = true;
            match wait {
                Some(wait) => {
                    tokio::select! {
                        _ = notification => {},
                        _ = tokio::time::sleep(wait.min(Duration::from_secs(3600))) => {},
                    }
                }
                None => notification.await,
            }
        }
    }
}

impl Drop for ManagedHop<'_> {
    fn drop(&mut self) {
        self.admissions.finish_preparing(self.domain);
    }
}

pub(crate) struct HopPermit {
    admissions: Arc<DomainAdmissions>,
    domain: String,
    changed: Arc<Notify>,
    // Until start, the FIFO turn still prevents a successor from overtaking.
    turn: Option<OwnedMutexGuard<()>>,
    delay: Duration,
    pub(crate) waited: bool,
}

impl HopPermit {
    pub(crate) fn start(&mut self) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        {
            let mut domains = self
                .admissions
                .domains
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            domain_state_mut(&mut domains, &self.domain)
                .managed
                .as_mut()
                .expect("managed host exists")
                .record_activity(self.delay);
        }
        drop(turn);
    }
}

impl Drop for HopPermit {
    fn drop(&mut self) {
        let ready = {
            let mut domains = self
                .admissions
                .domains
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let state = domain_state_mut(&mut domains, &self.domain);
            let was_full = state.in_flight
                == self
                    .admissions
                    .policy
                    .policy_for(&self.domain)
                    .concurrency();
            state.in_flight -= 1;
            let host = state.managed.as_mut().expect("managed host exists");
            if self.turn.is_none() {
                host.record_activity(self.delay);
            }
            was_full && host.preparing == 0
        };
        self.changed.notify_waiters();
        if ready {
            self.admissions.wake_managed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_with_jitter_keeps_delay_within_configured_range() {
        let base = Duration::from_millis(10);
        let jitter = Duration::from_millis(50);

        for _ in 0..100 {
            let delay = delay_with_jitter(base, Some(jitter));
            assert!(delay >= base);
            assert!(delay <= base + jitter);
        }
    }

    #[test]
    fn delay_with_jitter_returns_base_when_jitter_is_disabled() {
        let base = Duration::from_millis(10);

        assert_eq!(delay_with_jitter(base, None), base);
        assert_eq!(delay_with_jitter(base, Some(Duration::ZERO)), base);
    }
}
