#![cfg(all(feature = "persistence", feature = "sqlite"))]

use std::path::Path;

use kumo::{
    FileFrontier,
    engine::CrawlEngine,
    error::{ErrorPolicy, KumoError},
    extract::Response,
    fetch::MockFetcher,
    spider::{Output, Spider},
    store::SqliteStore,
};

fn frontier_snapshot(dir: &Path) -> serde_json::Value {
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let filename = manifest["snapshot"]["file"].as_str().unwrap();
    serde_json::from_slice(&std::fs::read(dir.join(filename)).unwrap()).unwrap()
}

struct LeaseSpider;

#[async_trait::async_trait]
impl Spider for LeaseSpider {
    type Item = serde_json::Value;

    fn name(&self) -> &str {
        "lease-spider"
    }

    fn start_urls(&self) -> Vec<String> {
        vec!["https://example.com".to_string()]
    }

    async fn parse(&self, _response: &Response) -> Result<Output<Self::Item>, KumoError> {
        Ok(Output::new())
    }
}

struct RetryExhaustedSpider;

#[async_trait::async_trait]
impl Spider for RetryExhaustedSpider {
    type Item = serde_json::Value;

    fn name(&self) -> &str {
        "retry-exhausted-spider"
    }

    fn start_urls(&self) -> Vec<String> {
        vec!["https://example.com/retry-exhausted".to_string()]
    }

    async fn parse(&self, _response: &Response) -> Result<Output<Self::Item>, KumoError> {
        Err(KumoError::parse_msg("parse failed"))
    }

    fn on_error(&self, _url: &str, _err: &KumoError) -> ErrorPolicy {
        ErrorPolicy::Retry(0)
    }
}

#[tokio::test]
async fn engine_acks_leased_request_after_success() {
    let dir = tempfile::tempdir().unwrap();
    let frontier = FileFrontier::open(dir.path()).unwrap();
    let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
    let fetcher = MockFetcher::new().with_response("https://example.com", 200, "<h1>ok</h1>");

    let stats = CrawlEngine::builder()
        .frontier(frontier)
        .fetcher(fetcher)
        .respect_robots_txt(false)
        .store(store)
        .run(LeaseSpider)
        .await
        .unwrap();

    assert_eq!(stats.pages_crawled, 1);
    let snapshot = frontier_snapshot(dir.path());
    assert!(snapshot["queue"].as_array().unwrap().is_empty());
    assert!(snapshot["leases"].as_array().unwrap().is_empty());
    assert!(snapshot["dead_letters"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn engine_dead_letters_leased_request_after_retry_exhaustion() {
    let dir = tempfile::tempdir().unwrap();
    let frontier = FileFrontier::open(dir.path()).unwrap();
    let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
    let url = "https://example.com/retry-exhausted";
    let fetcher = MockFetcher::new().with_response(url, 200, "<h1>bad</h1>");

    let stats = CrawlEngine::builder()
        .frontier(frontier)
        .fetcher(fetcher)
        .respect_robots_txt(false)
        .store(store)
        .run(RetryExhaustedSpider)
        .await
        .unwrap();

    assert_eq!(stats.retry_exhausted, 1);
    let snapshot = frontier_snapshot(dir.path());
    assert!(snapshot["queue"].as_array().unwrap().is_empty());
    assert!(snapshot["leases"].as_array().unwrap().is_empty());
    let dead_letters = snapshot["dead_letters"].as_array().unwrap();
    assert_eq!(dead_letters.len(), 1);
    assert_eq!(dead_letters[0]["request"]["request"]["url"], url);
    assert_eq!(dead_letters[0]["reason"], "retry_exhausted");
}
