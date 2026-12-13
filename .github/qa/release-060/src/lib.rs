#![cfg(feature = "backend")]

use kumo::frontier::Frontier;
use kumo::prelude::*;
use kumo::store::ItemStore;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

pub const URL: &str = "http://127.0.0.1:9/hosted-fixture";
pub const WATCHDOG: Duration = Duration::from_secs(25);
pub const GOOD: &str = "durable fixture item";
pub const BAD: &str = "fixture must reject this item";
pub const PASSWORD: &str = "kumo-runner-only";

pub fn postgres_url() -> String {
    let port: u16 = std::env::var("QA_POSTGRES_PORT").unwrap().parse().unwrap();
    format!("postgres://postgres:{PASSWORD}@127.0.0.1:{port}/kumo_qa")
}

pub fn redis_url(user: &str) -> String {
    let port: u16 = std::env::var("QA_REDIS_PORT").unwrap().parse().unwrap();
    format!("redis://{user}:{PASSWORD}@127.0.0.1:{port}/")
}

pub fn snapshot(dir: &Path) -> Value {
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let name = manifest["snapshot"]["file"].as_str().unwrap();
    serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap()
}

pub struct ItemSpider {
    pub seed: bool,
    pub marker: &'static str,
}

#[async_trait::async_trait]
impl Spider for ItemSpider {
    type Item = Value;

    fn name(&self) -> &str {
        "hosted-qa"
    }

    fn start_urls(&self) -> Vec<String> {
        if self.seed {
            vec![URL.to_owned()]
        } else {
            Vec::new()
        }
    }

    async fn parse(&self, _: &Response) -> Result<Output<Value>, KumoError> {
        Ok(Output::new().item(json!({"marker": self.marker})))
    }
}

pub fn engine(
    frontier: impl Frontier + 'static,
    store: impl ItemStore + 'static,
    buffered: bool,
) -> CrawlEngine {
    let engine = CrawlEngine::builder()
        .concurrency(1)
        .respect_robots_txt(false)
        .frontier(frontier)
        .store(store)
        .fetcher(MockFetcher::new().with_response(URL, 200, "<p>hosted fixture</p>"));
    if buffered {
        engine.store_buffer(4, 4)
    } else {
        engine
    }
}
