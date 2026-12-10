use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rand::Rng;

use crate::{
    frontier::{DeadLetterReason, Frontier, FrontierLease, FrontierLeaseId},
    request::{CrawlRequest, FrontierRequest},
};

use super::{fingerprint::FingerprintPolicy, policy::PolitenessPolicy};

#[derive(Debug, Default)]
struct DomainState {
    in_flight: usize,
    next_available_at: Option<Instant>,
    robots_delay: Option<Duration>,
}

struct DomainAdmissions {
    policy: PolitenessPolicy,
    domains: Mutex<HashMap<String, DomainState>>,
}

pub struct CrawlScheduler {
    frontier: Arc<dyn Frontier>,
    fingerprint_policy: FingerprintPolicy,
    admissions: Arc<DomainAdmissions>,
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
    pub(crate) admission: AdmissionTicket,
}

impl AdmittedRequest {
    fn into_legacy_request(mut self) -> FrontierRequest {
        // Public polling hands the reservation to the caller's matching finish call.
        self.admission.reservation = None;
        self.scheduled.into_request()
    }
}

pub(crate) enum SchedulerPoll {
    Ready(Box<AdmittedRequest>),
    Pending(Duration),
    Empty,
}

enum CandidateState {
    Ready(AdmissionTicket),
    Pending(Duration),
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
        Self {
            frontier,
            fingerprint_policy: FingerprintPolicy::default(),
            admissions: Arc::new(DomainAdmissions {
                policy,
                domains: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn with_fingerprint_policy(mut self, policy: FingerprintPolicy) -> Self {
        self.fingerprint_policy = policy;
        self
    }

    pub async fn push_request(&self, request: CrawlRequest, depth: usize) -> bool {
        self.frontier
            .push_request(self.apply_fingerprint(request), depth)
            .await
    }

    pub async fn push_request_force(&self, queued: FrontierRequest) {
        self.frontier.push_request_force(queued).await;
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
        match self.poll_next().await {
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

    pub(crate) async fn poll_ready(&self) -> Result<SchedulerPoll, crate::error::KumoError> {
        self.poll_next().await
    }

    pub async fn next_ready(&self) -> Option<FrontierRequest> {
        loop {
            match self.poll_next().await {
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

    async fn poll_next(&self) -> Result<SchedulerPoll, crate::error::KumoError> {
        self.frontier.check_health().await?;

        let queued_len = self.frontier.len().await;
        self.frontier.check_health().await?;

        if queued_len == 0 {
            let delay = self.frontier.next_ready_delay().await;
            self.frontier.check_health().await?;
            return Ok(delay.map_or(SchedulerPoll::Empty, SchedulerPoll::Pending));
        }

        let mut deferred = Vec::new();
        let mut shortest_wait: Option<Duration> = None;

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

            match self.classify_candidate(scheduled.queued()) {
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
                CandidateState::Pending(wait) => {
                    shortest_wait = Some(shortest_wait.map_or(wait, |current| current.min(wait)));
                    deferred.push(scheduled);
                }
            }
        }

        self.requeue_deferred_healthy(deferred).await?;

        if let Some(wait) = shortest_wait {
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

    fn classify_candidate(&self, queued: &FrontierRequest) -> CandidateState {
        if let Some(scheduled_at) = queued.scheduled_at()
            && let Ok(wait) = scheduled_at.duration_since(std::time::SystemTime::now())
        {
            return CandidateState::Pending(wait);
        }

        let Some(domain) = queued.request().domain_key() else {
            return CandidateState::Ready(AdmissionTicket { reservation: None });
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
        CandidateState::Ready(AdmissionTicket {
            reservation: Some((Arc::clone(self), domain.to_owned())),
        })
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
