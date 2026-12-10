use std::{
    cell::RefCell,
    future::{Future, pending},
    time::{Duration, SystemTime},
};

use reqwest::{
    Method, StatusCode,
    header::{
        AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HOST,
        PROXY_AUTHORIZATION, REFERER, TRANSFER_ENCODING, WWW_AUTHENTICATE,
    },
};
use tokio::time::Instant;
use url::Url;

use super::HttpFetcher;
use crate::{
    error::{KumoError, ManagedHttpError},
    extract::Response,
    middleware::FetchRequest,
    robots::{ManagedRobots, RobotsApproval, RobotsDecision},
    scheduler::ManagedAdmission,
};

const MAX_FOLLOWED_REDIRECTS: usize = 10;
const LEASE_HEADROOM: Duration = Duration::from_secs(5);
const LEASE_RECHECK: Duration = Duration::from_secs(1);
const MAX_INLINE_ROBOTS_WAIT: Duration = Duration::from_secs(60);

pub(crate) enum ManagedFailure {
    Error(KumoError),
    DomainDenied,
    RobotsDenied,
    Deferred(Recovery),
}

pub(crate) enum Recovery {
    Robots(Duration),
    LeaseBoundary,
}

impl Recovery {
    pub(crate) fn delay(&self) -> Duration {
        match self {
            Self::Robots(delay) => *delay,
            Self::LeaseBoundary => LEASE_RECHECK,
        }
    }

    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Robots(_) => "robots_rate_limited",
            Self::LeaseBoundary => "lease_headroom",
        }
    }
}

impl From<KumoError> for ManagedFailure {
    fn from(error: KumoError) -> Self {
        Self::Error(error)
    }
}

impl From<ManagedHttpError> for ManagedFailure {
    fn from(error: ManagedHttpError) -> Self {
        Self::Error(error.into())
    }
}

pub(crate) struct ManagedHttp {
    http: HttpFetcher,
    robots: Option<ManagedRobots>,
}

impl ManagedHttp {
    pub(crate) fn new(http: HttpFetcher, robots: Option<ManagedRobots>) -> Self {
        Self { http, robots }
    }

    pub(crate) async fn fetch(
        &self,
        request: &FetchRequest,
        admission: ManagedAdmission,
        expiry: Option<SystemTime>,
        allowed: impl Fn(&Url) -> bool,
    ) -> Result<Response, ManagedFailure> {
        let deadline = Deadline::new(self.http.request_timeout(), expiry);
        deadline
            .wait(self.fetch_hops(request, admission, &deadline, allowed))
            .await?
    }

    async fn fetch_hops(
        &self,
        request: &FetchRequest,
        mut admission: ManagedAdmission,
        deadline: &Deadline,
        allowed: impl Fn(&Url) -> bool,
    ) -> Result<Response, ManagedFailure> {
        let client = self.http.client_for(request).await?;
        let mut next_request = HttpFetcher::build_request(&client, request)?;
        let mut network_time = Duration::ZERO;

        let mut waited_for_robots = false;
        for followed in 0..=MAX_FOLLOWED_REDIRECTS {
            let url = next_request.url();
            let domain = url
                .host_str()
                .filter(|_| matches!(url.scheme(), "http" | "https"))
                .ok_or(ManagedHttpError::UnsupportedRedirectTarget)?;
            if !allowed(url) {
                return Err(ManagedFailure::DomainDenied);
            }

            let outgoing = next_request
                .try_clone()
                .expect("managed HTTP request body is buffered");

            let hop = admission.begin_hop(domain);
            let mut permit = loop {
                let approval = self
                    .check_robots(url, deadline, &mut waited_for_robots)
                    .await?;
                let delay = approval.as_ref().and_then(|approval| approval.crawl_delay);
                let permit = hop.acquire(delay).await;
                if approval.is_none_or(|approval| approval.is_current(permit.waited)) {
                    break permit;
                }
                // The origin was revalidated or the rules expired while in
                // line. Give back the unused slot before asking robots again.
                drop(permit);
            };
            deadline.check()?;
            permit.start();
            drop(hop);
            let sent_at = std::time::Instant::now();
            let (response, target) = send_without_following(&client, outgoing)
                .await
                .map_err(KumoError::Fetch)?;

            let status = response.status();
            let Some(mut target) = target else {
                let effective_url = response.url().to_string();
                let result = self
                    .http
                    .read_response(response, request, effective_url, sent_at, network_time)
                    .await;
                drop(permit);
                return result.map_err(ManagedFailure::Error);
            };

            network_time = network_time.saturating_add(sent_at.elapsed());
            // Drop the intermediate response before releasing capacity and
            // before the next hop can await policy or admission.
            drop(response);
            drop(permit);
            if followed == MAX_FOLLOWED_REDIRECTS {
                return Err(ManagedHttpError::RedirectLimit.into());
            }
            if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
                return Err(ManagedHttpError::UnsupportedRedirectTarget.into());
            }
            // Only the initial request builder handles URL credentials. A
            // redirect target cannot introduce new authorization via userinfo.
            let _ = target.set_username("");
            let _ = target.set_password(None);
            target.set_fragment(None);
            apply_redirect(&mut next_request, target, status);
        }
        unreachable!("the final iteration either returns a response or enforces the hop limit")
    }

    async fn check_robots(
        &self,
        url: &Url,
        deadline: &Deadline,
        waited_for_robots: &mut bool,
    ) -> Result<Option<RobotsApproval>, ManagedFailure> {
        let Some(robots) = &self.robots else {
            return Ok(None);
        };
        loop {
            match robots.check(url).await {
                RobotsDecision::Allow(approval) => return Ok(Some(approval)),
                RobotsDecision::Deny => return Err(ManagedFailure::RobotsDenied),
                RobotsDecision::Defer(delay) => {
                    if *waited_for_robots
                        || delay > MAX_INLINE_ROBOTS_WAIT
                        || !deadline.can_wait(delay)
                    {
                        return Err(ManagedFailure::Deferred(Recovery::Robots(
                            delay.max(LEASE_RECHECK),
                        )));
                    }
                    *waited_for_robots = true;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

tokio::task_local! {
    static RESOLVED_REDIRECT: RefCell<Option<Url>>;
}

pub(crate) fn capture_redirect() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        // Reqwest/tower-http recognizes redirect statuses and resolves Location
        // before asking this policy. Reuse that exact result without following.
        let _ = RESOLVED_REDIRECT.try_with(|slot| {
            *slot.borrow_mut() = Some(attempt.url().clone());
        });
        attempt.stop()
    })
}

pub(crate) async fn send_without_following(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<(reqwest::Response, Option<Url>), reqwest::Error> {
    RESOLVED_REDIRECT
        .scope(RefCell::new(None), async move {
            let response = client.execute(request).await?;
            Ok((response, RESOLVED_REDIRECT.with(RefCell::take)))
        })
        .await
}

fn redirect_referer(previous: &Url, next: &Url) -> Option<reqwest::header::HeaderValue> {
    if previous.scheme() == "https" && next.scheme() == "http" {
        return None;
    }
    let mut referer = previous.clone();
    let _ = referer.set_username("");
    let _ = referer.set_password(None);
    referer.set_fragment(None);
    referer.as_str().parse().ok()
}

fn apply_redirect(request: &mut reqwest::Request, target: Url, status: StatusCode) {
    let previous = request.url();
    let cross_origin = previous.scheme() != target.scheme()
        || previous.host_str() != target.host_str()
        || previous.port_or_known_default() != target.port_or_known_default();
    if let Some(referer) = redirect_referer(previous, &target) {
        request.headers_mut().insert(REFERER, referer);
    } else {
        request.headers_mut().remove(REFERER);
    }
    if status == StatusCode::SEE_OTHER
        || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
            && request.method() == Method::POST)
    {
        if request.method() != Method::HEAD {
            *request.method_mut() = Method::GET;
        }
        *request.body_mut() = None;
        for header in [
            CONTENT_TYPE,
            CONTENT_LENGTH,
            CONTENT_ENCODING,
            TRANSFER_ENCODING,
        ] {
            request.headers_mut().remove(header);
        }
    }

    if cross_origin {
        // Once removed, caller-supplied credentials stay removed for the rest
        // of the chain. Reqwest's selected client's jar still handles cookies.
        for header in [
            AUTHORIZATION,
            COOKIE,
            HOST,
            PROXY_AUTHORIZATION,
            WWW_AUTHENTICATE,
        ] {
            request.headers_mut().remove(header);
        }
        request.headers_mut().remove("cookie2");
    }
    *request.url_mut() = target;
}

struct Deadline {
    start: Instant,
    timeout: Option<Duration>,
    lease: Option<(SystemTime, Duration)>,
}

impl Deadline {
    fn new(timeout: Option<Duration>, expiry: Option<SystemTime>) -> Self {
        let start = Instant::now();
        let lease = expiry.map(|expiry| {
            let initial = expiry
                .duration_since(SystemTime::now())
                .unwrap_or_default()
                .saturating_sub(LEASE_HEADROOM);
            (expiry, initial)
        });
        Self {
            start,
            timeout,
            lease,
        }
    }

    fn remaining(&self) -> (Option<Duration>, Option<Duration>) {
        let elapsed = self.start.elapsed();
        let configured = self.timeout.map(|timeout| timeout.saturating_sub(elapsed));
        let lease = self.lease.map(|(expiry, initial)| {
            let wall = expiry
                .duration_since(SystemTime::now())
                .unwrap_or_default()
                .saturating_sub(LEASE_HEADROOM);
            initial.saturating_sub(elapsed).min(wall)
        });
        (configured, lease)
    }

    fn can_wait(&self, delay: Duration) -> bool {
        let (configured, lease) = self.remaining();
        configured
            .into_iter()
            .chain(lease)
            .all(|remaining| delay < remaining)
    }

    fn check(&self) -> Result<Option<Duration>, ManagedFailure> {
        let (configured, lease) = self.remaining();
        if lease.is_some_and(|remaining| remaining.is_zero()) {
            return Err(ManagedFailure::Deferred(Recovery::LeaseBoundary));
        }
        if configured.is_some_and(|remaining| remaining.is_zero()) {
            return Err(ManagedHttpError::DeadlineExceeded.into());
        }
        let lease_wake = lease.map(|remaining| remaining.min(LEASE_RECHECK));
        Ok(configured.into_iter().chain(lease_wake).min())
    }

    async fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, ManagedFailure> {
        tokio::pin!(future);
        loop {
            let delay = self.check()?;
            tokio::select! {
                biased;
                _ = async {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay.min(Duration::from_secs(3600))).await;
                    } else {
                        pending::<()>().await;
                    }
                } => {},
                result = &mut future => {
                    self.check()?;
                    return Ok(result);
                }
            }
        }
    }
}
