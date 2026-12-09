use super::Frontier;
use crate::{
    logging::target,
    request::{CrawlRequest, FrontierRequest},
};
use bloomfilter::Bloom;
use std::{cmp::Ordering, collections::BinaryHeap};
use tokio::sync::Mutex;

struct MemoryQueueEntry {
    queued: FrontierRequest,
}

impl PartialEq for MemoryQueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.queued.request.priority_value() == other.queued.request.priority_value()
            && self.queued.sequence == other.queued.sequence
    }
}

impl Eq for MemoryQueueEntry {}

impl PartialOrd for MemoryQueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MemoryQueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.queued
            .request
            .priority_value()
            .cmp(&other.queued.request.priority_value())
            .then_with(|| other.queued.sequence.cmp(&self.queued.sequence))
    }
}

/// Default expected unique URL capacity used to size [`MemoryFrontier`]'s Bloom filter.
pub(crate) const DEFAULT_EXPECTED_URLS: usize = 1_000_000;

/// In-memory frontier: a priority queue + Bloom filter for O(1) URL deduplication.
pub struct MemoryFrontier {
    queue: Mutex<BinaryHeap<MemoryQueueEntry>>,
    seen: Mutex<Bloom<String>>,
}

impl MemoryFrontier {
    /// Create a frontier sized for `expected_urls` unique URLs at a 0.1% target
    /// false-positive rate.
    ///
    /// `expected_urls` is a Bloom filter sizing hint, not a hard limit on how
    /// many pages the crawl may visit (use [`CrawlEngine::max_pages`](crate::engine::CrawlEngine::max_pages)
    /// to cap crawled pages). Passing `0` is normalized to the default
    /// `1_000_000` capacity (with a warning log) to prevent a zero-capacity
    /// Bloom filter initialization panic without creating an undersized filter.
    ///
    /// **Note:** The 0.1% false-positive target applies up to the configured
    /// `expected_urls` capacity; inserting more unique URLs than `expected_urls`
    /// increases the false-positive rate as the fixed-size filter saturates,
    /// causing additional unseen URLs to be skipped. For crawls that require
    /// 100% URL coverage, use [`FileFrontier`](crate::frontier::FileFrontier)
    /// (which stores exact URLs) or a custom `Frontier` implementation.
    pub fn new(expected_urls: usize) -> Self {
        let expected_urls = if expected_urls == 0 {
            tracing::warn!(
                target: target::CRAWL,
                event = "frontier.memory.invalid_expected_urls",
                requested = 0usize,
                effective = DEFAULT_EXPECTED_URLS,
                "MemoryFrontier::new(0) is invalid; falling back to default expected_urls of 1_000_000."
            );
            DEFAULT_EXPECTED_URLS
        } else {
            expected_urls
        };
        Self {
            queue: Mutex::new(BinaryHeap::new()),
            seen: Mutex::new(
                Bloom::new_for_fp_rate(expected_urls, 0.001)
                    .expect("valid bloom filter parameters"),
            ),
        }
    }
}

impl Default for MemoryFrontier {
    fn default() -> Self {
        Self::new(DEFAULT_EXPECTED_URLS)
    }
}

#[async_trait::async_trait]
impl Frontier for MemoryFrontier {
    async fn push(&self, url: String, depth: usize) -> bool {
        self.push_request(CrawlRequest::get(url), depth).await
    }

    async fn push_force(&self, url: String, depth: usize, retry_count: u32) {
        self.push_request_force(FrontierRequest::new(
            CrawlRequest::get(url),
            depth,
            retry_count,
        ))
        .await;
    }

    async fn pop(&self) -> Option<(String, usize, u32)> {
        self.pop_request().await.map(|queued| {
            (
                queued.request.url().to_string(),
                queued.depth,
                queued.retry_count,
            )
        })
    }

    async fn push_request(&self, request: CrawlRequest, depth: usize) -> bool {
        let mut seen = self.seen.lock().await;
        let seen_key = request.dedup_key().to_string();
        if !request.dont_filter_enabled() && seen.check(&seen_key) {
            return false;
        }
        if !request.dont_filter_enabled() {
            seen.set(&seen_key);
        }
        drop(seen);
        self.queue.lock().await.push(MemoryQueueEntry {
            queued: FrontierRequest::new(request, depth, 0),
        });
        true
    }

    async fn push_request_force(&self, queued: FrontierRequest) {
        self.queue.lock().await.push(MemoryQueueEntry { queued });
    }

    async fn pop_request(&self) -> Option<FrontierRequest> {
        self.queue.lock().await.pop().map(|entry| entry.queued)
    }

    async fn len(&self) -> usize {
        self.queue.lock().await.len()
    }
}
