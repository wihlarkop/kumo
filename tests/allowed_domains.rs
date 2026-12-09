use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kumo::{
    engine::CrawlEngine,
    error::KumoError,
    events::{CrawlEvent, RequestSkipReason},
    extract::Response,
    fetch::{Fetcher, MockFetcher},
    middleware::FetchRequest,
    spider::{Output, Spider},
};
use tokio::sync::broadcast::error::TryRecvError;

#[derive(Clone)]
struct RecordingFetcher {
    inner: Arc<MockFetcher>,
    fetched: Arc<Mutex<Vec<String>>>,
}

impl RecordingFetcher {
    fn new() -> Self {
        Self {
            inner: Arc::new(MockFetcher::new().with_default(200, "<h1>ok</h1>")),
            fetched: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn fetched_urls(&self) -> Vec<String> {
        self.fetched.lock().unwrap().clone()
    }
}

#[async_trait]
impl Fetcher for RecordingFetcher {
    async fn fetch(&self, request: &FetchRequest) -> Result<Response, KumoError> {
        self.fetched.lock().unwrap().push(request.url().to_string());
        self.inner.fetch(request).await
    }
}

struct ScopeSpider {
    name: &'static str,
    allowed: Vec<&'static str>,
    starts: Vec<String>,
    follows: Vec<String>,
}

#[async_trait]
impl Spider for ScopeSpider {
    type Item = serde_json::Value;

    fn name(&self) -> &str {
        self.name
    }

    fn start_urls(&self) -> Vec<String> {
        self.starts.clone()
    }

    fn allowed_domains(&self) -> Vec<&str> {
        self.allowed.clone()
    }

    async fn parse(&self, response: &Response) -> Result<Output<Self::Item>, KumoError> {
        let mut output = Output::new().item(serde_json::json!({ "url": response.url() }));
        if self.starts.iter().any(|s| s == response.url()) {
            output = output.follow_many(self.follows.clone());
        }
        Ok(output)
    }
}

fn drain_events(rx: &mut tokio::sync::broadcast::Receiver<CrawlEvent>) -> Vec<CrawlEvent> {
    let mut events = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => events.push(event),
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            Err(TryRecvError::Lagged(_)) => continue,
        }
    }
    events
}

fn denied_urls(events: &[CrawlEvent]) -> Vec<(String, usize, Option<usize>)> {
    events
        .iter()
        .filter_map(|event| match event {
            CrawlEvent::RequestSkipped {
                url,
                depth,
                spider_index,
                reason: RequestSkipReason::DomainDenied,
                ..
            } => Some((url.clone(), *depth, *spider_index)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn allowed_domains_enforces_hostname_boundaries_on_follows() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .event_channel(256);

    let start = "https://example.com/start";
    let allowed_follows = vec![
        "https://example.com/exact".to_string(),
        "https://a.example.com/sub".to_string(),
        "https://a.b.example.com/deep".to_string(),
        "https://example.com:8443/port".to_string(),
    ];
    let denied_follows = vec![
        "https://notexample.com/suffix".to_string(),
        "https://evil-example.com/hyphen".to_string(),
        "https://example.com.evil.test/prefix".to_string(),
        "https://example.com@evil.com/userinfo".to_string(),
        "https://evil.com/example.com".to_string(),
        "file:///etc/passwd".to_string(),
        "mailto:user@example.com".to_string(),
        "not a valid url".to_string(),
    ];

    let mut follows = allowed_follows.clone();
    follows.extend(denied_follows.clone());

    let stats = engine
        .run(ScopeSpider {
            name: "boundary",
            allowed: vec!["example.com"],
            starts: vec![start.to_string()],
            follows,
        })
        .await
        .unwrap();

    let fetched = fetcher.fetched_urls();
    assert_eq!(stats.pages_crawled, 1 + allowed_follows.len() as u64);
    assert!(fetched.contains(&start.to_string()));
    for url in &allowed_follows {
        assert!(fetched.contains(url), "expected {url} to be fetched");
    }
    for url in &denied_follows {
        assert!(!fetched.contains(url), "expected {url} NOT to be fetched");
    }

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    for url in &denied_follows {
        assert!(
            denied
                .iter()
                .any(|(u, depth, idx)| u == url && *depth == 1 && idx.is_none()),
            "expected DomainDenied skip event for follow URL {url}, got: {denied:?}"
        );
    }
}

#[tokio::test]
async fn allowed_domains_normalizes_case_fqdn_dot_and_leading_dot() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .event_channel(256);

    let start = "https://SUB.example.com/start";
    let allowed_follows = vec![
        "https://a.example.com./p".to_string(),
        "https://EXAMPLE.COM./root".to_string(),
        "https://sub.other.test/ok".to_string(),
        "https://other.test/ok".to_string(),
    ];
    let denied_follows = vec![
        "https://notexample.com./bad".to_string(),
        "https://notother.test/bad".to_string(),
        "https://example.com../double-dot".to_string(),
        "https://.example.com/leading-dot".to_string(),
    ];

    let mut follows = allowed_follows.clone();
    follows.extend(denied_follows.clone());

    let stats = engine
        .run(ScopeSpider {
            name: "normalization",
            allowed: vec!["Example.COM.", ".other.test"],
            starts: vec![start.to_string()],
            follows,
        })
        .await
        .unwrap();

    let fetched = fetcher.fetched_urls();
    assert_eq!(stats.pages_crawled, 1 + allowed_follows.len() as u64);
    for url in &allowed_follows {
        assert!(fetched.contains(url), "expected {url} to be fetched");
    }
    for url in &denied_follows {
        assert!(!fetched.contains(url), "expected {url} NOT to be fetched");
    }

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    assert_eq!(denied.len(), denied_follows.len());
}

#[tokio::test]
async fn allowed_domains_normalizes_idna_and_punycode() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .event_channel(256);

    let start = "https://xn--mnchen-3ya.de/start";
    let allowed_follows = vec![
        "https://shop.münchen.de/p".to_string(),
        "https://münchen.de./fqdn".to_string(),
        "https://sub.xn--mnchen-3ya.de./fqdn-puny".to_string(),
    ];
    let denied_follows = vec![
        "https://notmünchen.de/bad".to_string(),
        "https://xn--notmnchen-t9a.de/bad-puny".to_string(),
        "https://evil-xn--mnchen-3ya.de/hyphen".to_string(),
    ];

    let mut follows = allowed_follows.clone();
    follows.extend(denied_follows.clone());

    let stats = engine
        .run(ScopeSpider {
            name: "idna",
            allowed: vec!["münchen.de"],
            starts: vec![start.to_string()],
            follows,
        })
        .await
        .unwrap();

    let fetched = fetcher.fetched_urls();
    assert_eq!(stats.pages_crawled, 1 + allowed_follows.len() as u64);
    for url in &allowed_follows {
        assert!(fetched.contains(url), "expected {url} to be fetched");
    }
    for url in &denied_follows {
        assert!(!fetched.contains(url), "expected {url} NOT to be fetched");
    }

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    for url in &denied_follows {
        assert!(
            denied.iter().any(|(u, depth, _)| u == url && *depth == 1),
            "expected DomainDenied for {url}"
        );
    }
}

#[tokio::test]
async fn allowed_domains_enforces_exact_ipv4_equality() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .event_channel(256);

    let start = "http://127.0.0.1:8080/a";
    let denied_follows = vec![
        "http://10.127.0.0.1/invalid".to_string(),
        "http://127.0.0.2/other".to_string(),
        "http://10.0.1.1/other".to_string(),
        "http://sub.127.0.0.1/sub".to_string(),
    ];

    let stats = engine
        .run(ScopeSpider {
            name: "ipv4",
            allowed: vec!["127.0.0.1"],
            starts: vec![start.to_string()],
            follows: denied_follows.clone(),
        })
        .await
        .unwrap();

    assert_eq!(stats.pages_crawled, 1);
    assert_eq!(fetcher.fetched_urls(), vec![start.to_string()]);

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    assert_eq!(denied.len(), denied_follows.len());
}

#[tokio::test]
async fn allowed_domains_rejects_partial_ipv4_suffix_entries() {
    for partial in ["0.1", "1.1"] {
        let fetcher = RecordingFetcher::new();
        let (engine, mut rx) = CrawlEngine::builder()
            .concurrency(1)
            .respect_robots_txt(false)
            .fetcher(fetcher.clone())
            .event_channel(64);

        let starts = vec![
            "http://127.0.0.1/a".to_string(),
            "http://10.0.1.1/b".to_string(),
        ];

        let stats = engine
            .run(ScopeSpider {
                name: "partial-ipv4",
                allowed: vec![partial],
                starts: starts.clone(),
                follows: vec![],
            })
            .await
            .unwrap();

        assert_eq!(stats.pages_crawled, 0);
        assert!(fetcher.fetched_urls().is_empty());

        let events = drain_events(&mut rx);
        let denied = denied_urls(&events);
        assert_eq!(denied.len(), starts.len());
        for url in &starts {
            assert!(
                denied.iter().any(|(u, depth, _)| u == url && *depth == 0),
                "expected DomainDenied for {url} with allowed_domains=[{partial:?}]"
            );
        }
    }
}

#[tokio::test]
async fn allowed_domains_enforces_exact_ipv6_equality_bare_and_bracketed() {
    for allow_entry in ["::1", "[::1]"] {
        let fetcher = RecordingFetcher::new();
        let (engine, mut rx) = CrawlEngine::builder()
            .concurrency(1)
            .respect_robots_txt(false)
            .fetcher(fetcher.clone())
            .event_channel(64);

        let start = "http://[::1]:8080/a";
        let denied_url = "http://[2001:db8::1]/other";

        let stats = engine
            .run(ScopeSpider {
                name: "ipv6",
                allowed: vec![allow_entry],
                starts: vec![start.to_string()],
                follows: vec![denied_url.to_string()],
            })
            .await
            .unwrap();

        assert_eq!(stats.pages_crawled, 1);
        assert_eq!(fetcher.fetched_urls(), vec![start.to_string()]);

        let events = drain_events(&mut rx);
        let denied = denied_urls(&events);
        assert_eq!(denied, vec![(denied_url.to_string(), 1, None)]);
    }
}

#[tokio::test]
async fn allowed_domains_ignores_invalid_entries_fail_closed() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .event_channel(64);

    let starts = vec![
        "https://example.com/a".to_string(),
        "https://evil.test/b".to_string(),
    ];

    let stats = engine
        .run(ScopeSpider {
            name: "invalid-entries",
            allowed: vec![
                "",
                ".",
                "..",
                "..example.com",
                "example.com:8080",
                "https://example.com",
                "foo/bar",
                "*",
                "*.example.com",
                "   ",
            ],
            starts: starts.clone(),
            follows: vec![],
        })
        .await
        .unwrap();

    assert_eq!(stats.pages_crawled, 0);
    assert_eq!(stats.scheduled, 0);
    assert!(fetcher.fetched_urls().is_empty());

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    assert_eq!(denied.len(), starts.len());
    for url in &starts {
        assert!(denied.iter().any(|(u, depth, _)| u == url && *depth == 0));
    }
}

#[tokio::test]
async fn allowed_domains_enforces_scope_on_start_urls_in_run() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .event_channel(128);

    let allowed_seed = "https://example.com/allowed-seed";
    let denied_seed_suffix = "https://notexample.com/denied-seed";
    let denied_seed_other = "https://evil.test/denied-seed";

    let stats = engine
        .run(ScopeSpider {
            name: "seed-scope",
            allowed: vec!["example.com"],
            starts: vec![
                allowed_seed.to_string(),
                denied_seed_suffix.to_string(),
                denied_seed_other.to_string(),
            ],
            follows: vec![],
        })
        .await
        .unwrap();

    assert_eq!(stats.pages_crawled, 1);
    assert_eq!(stats.scheduled, 1);
    assert_eq!(fetcher.fetched_urls(), vec![allowed_seed.to_string()]);

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    assert_eq!(denied.len(), 2);
    assert!(
        denied
            .iter()
            .any(|(u, depth, idx)| u == denied_seed_suffix && *depth == 0 && idx.is_none())
    );
    assert!(
        denied
            .iter()
            .any(|(u, depth, idx)| u == denied_seed_other && *depth == 0 && idx.is_none())
    );
}

#[tokio::test]
async fn allowed_domains_enforces_scope_on_seeds_and_follows_in_run_all() {
    let fetcher = RecordingFetcher::new();
    let (engine, mut rx) = CrawlEngine::builder()
        .concurrency(2)
        .respect_robots_txt(false)
        .fetcher(fetcher.clone())
        .add_spider(ScopeSpider {
            name: "spider-alpha",
            allowed: vec!["alpha.example"],
            starts: vec![
                "https://alpha.example/seed".to_string(),
                "https://notalpha.example/seed-denied".to_string(),
            ],
            follows: vec![
                "https://sub.alpha.example/ok".to_string(),
                "https://evil-alpha.example/follow-denied".to_string(),
            ],
        })
        .add_spider(ScopeSpider {
            name: "spider-beta",
            allowed: vec!["beta.example"],
            starts: vec!["https://notbeta.example/all-seeds-denied".to_string()],
            follows: vec!["https://beta.example/unreachable".to_string()],
        })
        .event_channel(256);

    let stats = engine.run_all().await.unwrap();
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[0].pages_crawled, 2);
    assert_eq!(stats[0].scheduled, 2);
    assert_eq!(stats[1].pages_crawled, 0);
    assert_eq!(stats[1].scheduled, 0);

    let fetched = fetcher.fetched_urls();
    assert_eq!(fetched.len(), 2);
    assert!(fetched.contains(&"https://alpha.example/seed".to_string()));
    assert!(fetched.contains(&"https://sub.alpha.example/ok".to_string()));
    assert!(!fetched.contains(&"https://notalpha.example/seed-denied".to_string()));
    assert!(!fetched.contains(&"https://evil-alpha.example/follow-denied".to_string()));
    assert!(!fetched.contains(&"https://notbeta.example/all-seeds-denied".to_string()));

    let events = drain_events(&mut rx);
    let denied = denied_urls(&events);
    assert!(denied.contains(&(
        "https://notalpha.example/seed-denied".to_string(),
        0,
        Some(0)
    )));
    assert!(denied.contains(&(
        "https://evil-alpha.example/follow-denied".to_string(),
        1,
        Some(0)
    )));
    assert!(denied.contains(&(
        "https://notbeta.example/all-seeds-denied".to_string(),
        0,
        Some(1)
    )));
}
