use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use texting_robots::Robot;
use tokio::sync::Mutex;

use crate::{fetch::redirect::send_without_following, request::CrawlRequest};
use reqwest::StatusCode;

const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60); // 24 hours
const NEGATIVE_TTL: Duration = Duration::from_secs(60);
const MAX_MANAGED_ROBOTS_BYTES: usize = 512 * 1024;
const MAX_ROBOTS_REDIRECTS: usize = 5;

pub(crate) enum RobotsDecision {
    Allow(RobotsApproval),
    Deny,
    Defer(Duration),
}

enum ManagedRules {
    Rules {
        robot: Robot,
        crawl_delay: Option<Duration>,
    },
    Missing,
    Deny,
    RateLimited(Duration),
}

struct ManagedEntry {
    rules: ManagedRules,
    fetched: Instant,
    ttl: Duration,
}

type OriginRules = Arc<Mutex<Option<Arc<ManagedEntry>>>>;

pub(crate) struct RobotsApproval {
    origin: OriginRules,
    entry: Arc<ManagedEntry>,
    pub(crate) crawl_delay: Option<Duration>,
}

impl RobotsApproval {
    pub(crate) fn is_current(&self, waited: bool) -> bool {
        self.origin.try_lock().is_ok_and(|current| {
            current.as_ref().is_some_and(|entry| {
                Arc::ptr_eq(entry, &self.entry)
                    && (!waited || entry.ttl.is_zero() || entry.fetched.elapsed() < entry.ttl)
            })
        })
    }
}

/// Managed HTTP has a separate cache and a private no-follow robots client.
/// The origin lock serializes revalidation and is released on cancellation.
pub(crate) struct ManagedRobots {
    client: reqwest::Client,
    user_agent: String,
    ttl: Duration,
    origins: Mutex<HashMap<String, OriginRules>>,
}

impl ManagedRobots {
    pub(crate) fn new(client: reqwest::Client, user_agent: &str, ttl: Duration) -> Self {
        Self {
            client,
            user_agent: user_agent.to_owned(),
            ttl,
            origins: Mutex::default(),
        }
    }

    pub(crate) async fn check(&self, url: &url::Url) -> RobotsDecision {
        let Some(origin) = normalized_robots_origin(url) else {
            return RobotsDecision::Deny;
        };
        let state = self
            .origins
            .lock()
            .await
            .entry(origin.clone())
            .or_default()
            .clone();
        let mut entry = state.lock().await;
        if entry
            .as_ref()
            .is_none_or(|entry| entry.fetched.elapsed() >= entry.ttl)
        {
            let rules = self.retrieve(&origin).await.unwrap_or(ManagedRules::Deny);
            let ttl = match &rules {
                ManagedRules::Deny => self.ttl.min(NEGATIVE_TTL),
                ManagedRules::RateLimited(delay) => *delay,
                _ => self.ttl,
            };
            *entry = Some(Arc::new(ManagedEntry {
                rules,
                fetched: Instant::now(),
                ttl,
            }));
        }
        let entry = entry.as_ref().expect("robots entry populated");
        let allow = |crawl_delay| {
            RobotsDecision::Allow(RobotsApproval {
                origin: state.clone(),
                entry: entry.clone(),
                crawl_delay,
            })
        };
        match &entry.rules {
            ManagedRules::Rules { robot, crawl_delay } if robot.allowed(url.as_str()) => {
                allow(*crawl_delay)
            }
            ManagedRules::Missing => allow(None),
            ManagedRules::RateLimited(_) => {
                RobotsDecision::Defer(entry.ttl.saturating_sub(entry.fetched.elapsed()))
            }
            ManagedRules::Rules { .. } | ManagedRules::Deny => RobotsDecision::Deny,
        }
    }

    async fn retrieve(&self, origin: &str) -> Option<ManagedRules> {
        let mut url = url::Url::parse(&format!("{origin}/robots.txt")).ok()?;
        for followed in 0..=MAX_ROBOTS_REDIRECTS {
            let request = self.client.get(url.clone()).build().ok()?;
            let (mut response, target) =
                send_without_following(&self.client, request).await.ok()?;
            let status = response.status();
            if let Some(next) = target {
                if followed == MAX_ROBOTS_REDIRECTS
                    || normalized_robots_origin(&next).as_deref() != Some(origin)
                    || !next.username().is_empty()
                    || next.password().is_some()
                {
                    return None;
                }
                url = next;
                continue;
            }
            return match status {
                StatusCode::NOT_FOUND | StatusCode::GONE => Some(ManagedRules::Missing),
                StatusCode::TOO_MANY_REQUESTS => {
                    let fallback = self.ttl.min(NEGATIVE_TTL);
                    let delay = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(crate::middleware::status_retry::parse_retry_after)
                        .unwrap_or(fallback);
                    Some(ManagedRules::RateLimited(delay.max(Duration::from_secs(1))))
                }
                status if status.is_success() && status != StatusCode::PARTIAL_CONTENT => {
                    if response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .is_some_and(|value| {
                            value.to_str().map_or(true, |value| {
                                let media = value.split(';').next().unwrap_or("").trim();
                                !media.eq_ignore_ascii_case("text/plain")
                                    && !media.eq_ignore_ascii_case("application/octet-stream")
                            })
                        })
                    {
                        return None;
                    }
                    let mut bytes = Vec::new();
                    while let Some(chunk) = response.chunk().await.ok()? {
                        if chunk.len() > MAX_MANAGED_ROBOTS_BYTES - bytes.len() {
                            return None;
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    let text = std::str::from_utf8(&bytes)
                        .ok()?
                        .trim_start_matches('\u{feff}');
                    if text.contains('\0') || text.trim_start().starts_with('<') {
                        return None;
                    }
                    let robot = Robot::new(&self.user_agent, text.as_bytes()).ok()?;
                    let crawl_delay = parse_crawl_delay_for_agent(text, &self.user_agent);
                    Some(ManagedRules::Rules { robot, crawl_delay })
                }
                _ => None,
            };
        }
        None
    }
}

#[derive(Clone)]
struct CacheEntry {
    txt: Option<Arc<String>>,
    crawl_delay: Option<Duration>,
    fetched_at: Instant,
}

fn parse_crawl_delay_value(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

/// Parse the best matching `Crawl-delay` value for `user_agent`.
///
/// Exact user-agent groups take precedence over wildcard (`*`) groups.
pub fn parse_crawl_delay_for_agent(txt: &str, user_agent: &str) -> Option<Duration> {
    fn finish_group(
        agents: &[String],
        delay: Option<Duration>,
        wanted: &str,
        best: &mut Option<(u8, Duration)>,
    ) {
        let Some(delay) = delay else {
            return;
        };

        let score = agents.iter().fold(0, |score, agent| {
            if agent == wanted {
                score.max(2)
            } else if agent == "*" {
                score.max(1)
            } else {
                score
            }
        });

        if score > best.map_or(0, |(best_score, _)| best_score) {
            *best = Some((score, delay));
        }
    }

    let wanted = user_agent.to_ascii_lowercase();
    let mut best = None;
    let mut agents = Vec::new();
    let mut delay = None;
    let mut saw_directive = false;

    for raw_line in txt.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            finish_group(&agents, delay, &wanted, &mut best);
            agents.clear();
            delay = None;
            saw_directive = false;
            continue;
        }

        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();

        if name == "user-agent" {
            if saw_directive {
                finish_group(&agents, delay, &wanted, &mut best);
                agents.clear();
                delay = None;
                saw_directive = false;
            }
            agents.push(value.to_ascii_lowercase());
        } else {
            saw_directive = true;
            if name == "crawl-delay" && delay.is_none() {
                delay = parse_crawl_delay_value(value);
            }
        }
    }

    finish_group(&agents, delay, &wanted, &mut best);
    best.map(|(_, delay)| delay)
}

fn normalized_robots_origin(parsed: &url::Url) -> Option<String> {
    let default_port = match parsed.scheme() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };

    let host = parsed.host_str().filter(|host| !host.is_empty())?;
    let scheme = parsed.scheme();

    match parsed.port_or_known_default() {
        Some(port) if port != default_port => Some(format!("{scheme}://{host}:{port}")),
        _ => Some(format!("{scheme}://{host}")),
    }
}

/// Fetches and caches robots.txt for each HTTP(S) origin encountered during a crawl.
///
/// Cache entries are keyed by normalized `(scheme, host, effective port)` origin:
/// default ports (`:80` for `http`, `:443` for `https`) are omitted, while
/// non-default ports are preserved.
///
/// Entries expire after a configurable TTL (default: 24 hours), matching the
/// de-facto standard used by most crawlers. Expired entries are re-fetched
/// transparently on the next request to that origin.
///
/// A failed or missing robots.txt, or an unsupported/hostless URL, is treated
/// as allowing all paths.
pub struct RobotsCache {
    cache: Mutex<HashMap<String, CacheEntry>>,
    user_agent: String,
    ttl: Duration,
}

impl RobotsCache {
    pub fn new(user_agent: impl Into<String>) -> Self {
        Self::with_ttl(user_agent, DEFAULT_TTL)
    }

    pub fn with_ttl(user_agent: impl Into<String>, ttl: Duration) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            user_agent: user_agent.into(),
            ttl,
        }
    }

    /// Check whether `url` is allowed for this cache's user agent.
    ///
    /// Fetches robots.txt on the first request to an HTTP(S) origin, then reuses
    /// the cache until the TTL expires. Returns `true` (allowed) if fetching
    /// robots.txt fails, it is absent, or `url` is not a supported HTTP(S) URL
    /// with a host.
    pub async fn is_allowed(&self, client: &reqwest::Client, url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(url) else {
            return true;
        };
        self.is_allowed_parsed(client, &parsed, url).await
    }

    pub(crate) async fn is_request_allowed(
        &self,
        client: &reqwest::Client,
        request: &CrawlRequest,
    ) -> bool {
        let Some(parsed) = request.parsed_url() else {
            return true;
        };
        self.is_allowed_parsed(client, parsed, request.url()).await
    }

    async fn is_allowed_parsed(
        &self,
        client: &reqwest::Client,
        parsed: &url::Url,
        raw_url: &str,
    ) -> bool {
        let Some(entry) = self.entry_for_parsed_url(client, parsed).await else {
            return true;
        };
        Self::robot_allows(
            &self.user_agent,
            entry.txt.as_deref().map(|s| s.as_str()),
            raw_url,
        )
    }

    /// Return this URL's robots.txt `Crawl-delay`, if present for the cache user agent.
    pub async fn crawl_delay(&self, client: &reqwest::Client, url: &str) -> Option<Duration> {
        let parsed = url::Url::parse(url).ok()?;
        self.entry_for_parsed_url(client, &parsed)
            .await
            .and_then(|entry| entry.crawl_delay)
    }

    pub(crate) async fn request_crawl_delay(
        &self,
        client: &reqwest::Client,
        request: &CrawlRequest,
    ) -> Option<Duration> {
        self.entry_for_parsed_url(client, request.parsed_url()?)
            .await
            .and_then(|entry| entry.crawl_delay)
    }

    async fn entry_for_parsed_url(
        &self,
        client: &reqwest::Client,
        parsed: &url::Url,
    ) -> Option<CacheEntry> {
        let origin = normalized_robots_origin(parsed)?;

        // Return cached result if still fresh.
        {
            let cache = self.cache.lock().await;
            if let Some(entry) = cache.get(&origin)
                && entry.fetched_at.elapsed() < self.ttl
            {
                return Some(entry.clone());
            }
        }

        // Fetch (or re-fetch after TTL expiry).
        let robots_url = format!("{origin}/robots.txt");
        let txt = client
            .get(&robots_url)
            .send()
            .await
            .ok()
            .filter(|r| r.status().is_success())
            .map(|r| async move { r.text().await.ok() });

        let txt: Option<String> = match txt {
            Some(fut) => fut.await,
            None => None,
        };

        let txt = txt.map(Arc::new);
        let crawl_delay = txt
            .as_deref()
            .and_then(|txt| parse_crawl_delay_for_agent(txt, &self.user_agent));
        let entry = CacheEntry {
            txt,
            crawl_delay,
            fetched_at: Instant::now(),
        };
        self.cache.lock().await.insert(origin, entry.clone());
        Some(entry)
    }

    fn robot_allows(user_agent: &str, txt: Option<&str>, url: &str) -> bool {
        match txt {
            None => true,
            Some(content) => Robot::new(user_agent, content.as_bytes())
                .map(|r| r.allowed(url))
                .unwrap_or(true),
        }
    }
}
