---
description: Configure kumo crawlers for production runs with bounded scope, polite scheduling, durable output, reports, and recovery state.
---

# Production Crawling

Production crawlers need explicit scope, bounded concurrency, durable output,
and enough reporting to explain what happened after the process exits. Start
with the smallest configuration that protects the target site and gives you a
repeatable audit trail.

## Baseline Configuration

The runnable [`production_crawler.rs`](../examples.md) example has two modes.
With `persistence` enabled and `sqlite` disabled, it uses `MemoryFrontier` with
JSONL output. Its resumable mode requires
`features = ["persistence", "sqlite"]` and pairs `FileFrontier` with a
file-backed `SqliteStore`. Do not pair a lease-backed frontier with JSONL. The
lease-backed store restrictions and recovery limits below describe unreleased
`main`.

> **Note:** `stats_checkpoint(...)` and `store_buffer(...)` in the snippet below are available on `main` (unreleased) and are not yet part of published `kumo 0.5.0` on crates.io.

```rust
use std::time::Duration;

use kumo::{FileFrontier, store::SqliteStore};
use kumo::prelude::*;

let frontier = FileFrontier::open("production-frontier")?.flush_every(25);
let store = SqliteStore::builder("sqlite://production-quotes.db?mode=rwc")
    .table("items")
    .connect()
    .await?;
let recovered = frontier.state().await;
tracing::info!(
    queued = recovered.queued,
    seen = recovered.seen,
    "frontier recovered state"
);

let result = CrawlEngine::builder()
    .concurrency(16)
    .respect_robots_txt(true)
    .politeness(
        PolitenessPolicy::new()
            .per_domain_concurrency(2)
            .per_domain_delay(Duration::from_millis(500))
            .jitter(Duration::from_millis(250)),
    )
    .retry_policy(
        RetryPolicy::new(3)
            .base_delay(Duration::from_millis(250))
            .max_delay(Duration::from_secs(30))
            .jitter(true)
            .on_status(429)
            .on_status(500)
            .on_status(502)
            .on_status(503)
            .on_status(504),
    )
    .middleware(DefaultHeaders::new().user_agent("my-crawler/1.0"))
    .middleware(StatusRetry::new())
    .fingerprint_policy(FingerprintPolicy::default().strip_tracking_params(true))
    .frontier(frontier)
    .metrics_interval(Duration::from_secs(30))
    .stats_checkpoint("crawl-report.checkpoint.json")
    .store(store)
    .store_buffer(1_000, 100)
    .run(MySpider)
    .await;

let stats = match result {
    Ok(stats) => stats,
    Err(err) => {
        tracing::error!(error = %err, "crawl failed before final report");
        return Err(err);
    }
};

let report = CrawlReport::from(stats);
std::fs::write("crawl-report.json", report.to_json_string_pretty())
    .map_err(|e| KumoError::store("write crawl report", e))?;
```

This is the resumable mode of the
[`production_crawler.rs`](../examples.md) example: HTTP first, robots enabled,
per-domain politeness, retry timing handled by the scheduler, a persistent
frontier and SQL output, a bounded store buffer, and a final `CrawlReport`
after a successful run. A failed run returns its error instead; it does not
provide the final `CrawlStats` needed to build a report.

## Scope The Spider

Production spiders should define crawl boundaries in the spider, not only in
the infrastructure around it:

```rust
impl Spider for MySpider {
    type Item = MyItem;

    fn name(&self) -> &str {
        "my-spider"
    }

    fn allowed_domains(&self) -> Vec<&str> {
        vec!["example.com"]
    }

    fn max_depth(&self) -> Option<usize> {
        Some(5)
    }

    // start_urls() and parse() omitted
}
```

Use `allowed_domains()` to prevent accidental off-site crawls. Use
`max_depth()` when following arbitrary links. Use `max_pages()`, `max_items()`,
`max_errors()`, or `max_duration()` on the engine when a crawl job needs a hard
budget.

## Managed HTTP Redirects

The engine-built standard HTTP fetcher and its per-request proxy clients
check the actual URL after request middleware and before each send in
`run` and `run_all`. Each application hop uses the spider's hostname
concurrency and delay policy. A chain follows at most ten redirects. The
terminal response URL drives relative links, while request events and
retries use the original queued URL. One proxy assignment is used for the
chain. Caller-supplied credentials stripped during an origin change stay
stripped, and the selected client's cookie jar applies to each destination.

Robots checks use scheme, host, and effective port. The separate retrieval
client follows up to five same-origin robots redirects. Valid rules and
crawl delay apply. Missing (404/410) robots files allow access. Other
retrieval failures temporarily deny access, including invalid bodies,
cross-origin redirects, network failures, and 5xx. Successful rules and
missing responses use the configured TTL; temporary denials recheck within
the lesser of that TTL and 60 seconds. The managed robots body cap is
512 KiB. A 429 honors a valid Retry-After and can defer the original
request. `.respect_robots_txt(false)` opts out of robots retrieval and rules.

A configured `.request_timeout(...)` covers managed robots checks, hop
admission, application sends, and body reads together. A known frontier
expiry takes precedence when its five-second settlement margin is reached.
An absent expiry supplies no lease deadline. Per-read idle and decoded
response-body limits continue to apply. These checks operate on HTTP(S)
URLs and hostnames. Configure network egress controls separately if needed.

Supplying `.http_client_builder(...)`, a custom/prebuilt fetcher, stealth,
browser, or browser fallback uses the opaque path. Those backends retain
their own redirect behavior and the engine's original initial robots
preflight. See [HTTP Cache](http-cache.md) for the managed cache boundary.

## Choose Concurrency Conservatively

Global concurrency is only useful when the scheduler can run enough eligible
requests. For one public domain, the real limit is usually
`PolitenessPolicy::per_domain_concurrency()` plus the per-domain delay and any
robots crawl delay. Managed HTTP leaves queued requests in the frontier
when their initial hostname is already preparing a hop, at send capacity,
or cooling down. An existing chain preparing or waiting for a destination
also counts against new dispatch for that hostname. Request middleware
can change the hostname and each hop checks its actual destination.
Each started chain retains its logical task slot and original lease, so
chains that converge on a constrained destination can still fill the
global task limit. For managed HTTP, `timings.fetch` includes robots and
per-hop admission waits inside the fetch operation. `Response::elapsed()`
measures application network time for the chain. Opaque fetch timing starts
after the engine's initial preflight.
Use throughput, configured delays, and scheduler logs alongside reports before
raising concurrency.

Avoid sleeping inside `parse()` or middleware for crawl pacing. Let
`PolitenessPolicy`, `RetryPolicy`, and `StatusRetry` control scheduling so
workers are not held idle during retry backoff.

## Pick Durable Output

For lease-backed recovery, use the concrete built-in `PostgresStore` or
`SqliteStore` with `FileFrontier` or `RedisFrontier`. SQLite must use a
file-backed database if output needs to survive process exit. The managed
`store_buffer(queue_capacity, batch_size)` is supported with these stores, but
Kumo waits for a per-request completion barrier before acknowledging each
lease. The barrier can flush a partially filled batch sooner and reduce
batching efficiency. Other stores, custom lease-enabled frontiers, and
`ItemStream` are rejected for lease-backed crawls before the engine starts.

Use JSONL for a simple output file when request recovery is not required. To
keep JSONL, use the example's default `MemoryFrontier` mode and accept that
queued requests are not recovered after process exit.

Database stores are useful when the crawl output must land directly in a
database, but they can become the limiting stage. When reports show high
`store.queue_full_waits`, `store.queue_wait`, or backend write latency, reduce
crawl concurrency, increase batch size, or write JSONL and bulk-load later.

The store and frontier do not share a transaction. If the database commits an
item but the process stops before the lease acknowledgement is confirmed, that
request can be recovered and run again, producing a duplicate row. Direct SQL
writes can also leave earlier items from a request committed if a later item
fails. A buffered batch may contain items for multiple requests; if its write,
flush, or commit result is unconfirmed, those requests remain eligible for
recovery and replay may duplicate output. Use idempotent writes when duplicates
are not acceptable. Backend acknowledgements depend on PostgreSQL, SQLite,
Redis, and filesystem settings and do not promise universal power-loss
durability. Crawl events and store queue/write counters are not commit receipts.

## Keep Reports And State

Keep these artifacts together for each production run:

| Artifact | Why keep it |
| --- | --- |
| Scraped output | The data produced by the crawl |
| `crawl-report.json` | Final counters, rates, retry summary, timings, store stats, and stop reason for a successful run |
| Checkpoint report | Last known state if the process is interrupted |
| Frontier directory or Redis keys | Pending, seen, leased, delayed, and dead-letter request state for durable frontiers |
| Returned error, structured logs, and backend telemetry | Failure context when the run cannot produce a final report |

For short jobs, writing only the final report may be enough. For long-running
jobs, `stats_checkpoint(...)` gives you a periodically refreshed report
snapshot while the crawl is still running.

If a buffered store fails during the final flush, `run()` returns the store
error before buffered counters are copied into final stats. Diagnose that run
from the returned error, any `store.buffer_error` log emitted for an earlier
background batch failure, and the store backend's logs or telemetry. Do not
expect a final `CrawlReport` for that failed run.

## Disable Development Helpers

The HTTP cache is useful while developing selectors, but production crawls that
need fresh data should not use it. Cached responses can bypass normal fetch
latency and make rate, retry, and freshness signals misleading.

Browser fallback is useful when only some pages require JavaScript rendering.
If `browser_fallbacks` are common in the final report, size the job for browser
cost rather than HTTP cost.
