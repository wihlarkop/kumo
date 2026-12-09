use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use texting_robots::Robot;
use tokio::sync::Mutex;

use crate::request::CrawlRequest;

const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60); // 24 hours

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
    Some(Duration::from_secs_f64(seconds))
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
