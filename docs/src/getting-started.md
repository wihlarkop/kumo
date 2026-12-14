---
description: Install kumo and write your first Rust web spider in minutes - step-by-step guide with a complete working example.
---

# Getting Started

## Prerequisites

- **Rust 1.94+** (stable toolchain, Rust 2024 edition) declared in `Cargo.toml` (`rust-version = "1.94"`) for core `kumo` and standard features (Rust 1.94.0 locked-core verification passed in hosted QA #216; additional downstream consumer smoke and untested feature combinations remain tracked in [#128](https://github.com/wihlarkop/kumo/issues/128) and [#136](https://github.com/wihlarkop/kumo/issues/136) for final QA)
  - **Optional `stealth` feature:** In published `kumo 0.5.0`, the manifest requires `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"` (locked at `5.3.0` and `GPL-3.0` `2.2.6` in the `kumo-v0.5.0` repository `Cargo.lock`); because all compatible `wreq 5.x` and `wreq-util 2.x` releases are yanked on crates.io, Cargo's dependency resolver will not select them in a fresh downstream project without an existing lockfile pinning those versions. On `main` (unreleased), `stealth` requires non-yanked `wreq = "^0.16.5"` and `wreq-util = "^0.2.1"` (`Apache-2.0`), which declare `rust-version = "1.98"` (target MSRV **Rust 1.98+**, locked combination verified in #216; registry-backed consumers pending), plus **cmake** and **nasm** to build BoringSSL.
  - **Derive:** Published 0.5.0 with derive 0.1.3 requires direct `async-trait` and, for LLM fallback, `serde_json`. The candidate expands through `kumo::__private`; generated code requires neither a direct `async-trait` dependency nor a direct `serde_json` dependency. Keep dependencies used in your own code, including `async-trait` for an explicit `#[async_trait::async_trait]` on `impl Spider`. Derive builds standalone on Rust 1.85, while a Kumo core consumer needs Rust 1.94 or newer.
- `tokio` runtime
- `async-trait` crate (for `impl Spider`)

## Installation

### Standard (`kumo 0.5.0` published on crates.io)

Add `kumo` and its required runtime/trait dependencies to your `Cargo.toml`:

```toml
[dependencies]
kumo = "0.5"
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

### With `#[derive(Extract)]` (published `kumo 0.5.0` / `kumo-derive 0.1.3`)

Enable the `derive` feature on `kumo` rather than adding `kumo-derive` directly:

```toml
[dependencies]
kumo = { version = "0.5", features = ["derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
# Required on published kumo 0.5.0 when using #[extract(llm_fallback = "...")]:
# serde_json = "1"
```

### Unreleased candidate checkout (Planned `kumo 0.6.0` / `kumo-derive 0.2.0`)

To test the reviewed, unpublished candidate source before a crates.io release, replace `/path/to/your/kumo-checkout` with the path to your local candidate checkout (for example, expanded `#[derive(Extract)]` types or `#189` macro hygiene without direct `serde_json`):

```toml
[dependencies]
kumo = { path = "/path/to/your/kumo-checkout", features = ["derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

Note: `features = ["derive"]` does **not** enable `stealth`. Using `stealth` from the candidate checkout requires adding `"stealth"` to `features`, installing `cmake` and `nasm`, and targeting **Rust 1.98+**.

The published recipe resolves core `0.5.0` and compatible derive `0.1.3`. The reviewed candidate checkout uses core `0.6.0` and workspace derive `0.2.0`; enable `derive` on `kumo` to import `Extract` from the prelude. [hosted QA #216](https://github.com/wihlarkop/kumo/pull/216#issuecomment-7675466928) verified Rust 1.94.0 for locked core and representative path consumers, 1.85.0 for standalone derive, and 1.98.0 for locked stealth+browser on the pre-versioned source. [Windows QA](https://github.com/wihlarkop/kumo/issues/137#issuecomment-7673683241) exercised typed derive fallback and object_store 0.14 interoperability in path consumers. The scoped pre-versioned source QA described above is accepted; versioned package acceptance and untested feature combinations remain pending.

For optional features (database stores, browser mode, LLM extraction) and notes on published `0.5.0` versus unreleased `main` additions and compatibility changes, see [Feature Flags](feature-flags.md).

## Your First Spider

A spider has four required parts:

1. **An item type** - a `Serialize` struct representing what you scrape
2. **`name()`** - a unique identifier for this spider
3. **`start_urls()`** - where the crawl begins
4. **`parse()`** - how to extract items and follow links from a response

```rust
use kumo::prelude::*;
use serde::Serialize;

#[derive(Debug, Serialize)]
struct Quote {
    text: String,
    author: String,
}

struct QuotesSpider;

#[async_trait::async_trait]
impl Spider for QuotesSpider {
    type Item = Quote;

    fn name(&self) -> &str { "quotes" }

    fn start_urls(&self) -> Vec<String> {
        vec!["https://quotes.toscrape.com".into()]
    }

    async fn parse(&self, res: &Response) -> Result<Output<Self::Item>, KumoError> {
        let quotes: Vec<Quote> = res.css(".quote").iter().map(|el| Quote {
            text:   el.css(".text").first().map(|e| e.text()).unwrap_or_default(),
            author: el.css(".author").first().map(|e| e.text()).unwrap_or_default(),
        }).collect();

        // Follow pagination
        let next = res.css("li.next a").first()
            .and_then(|el| el.attr("href"))
            .map(|href| res.urljoin(&href));

        let mut output = Output::new().items(quotes);
        if let Some(url) = next { output = output.follow(url); }
        Ok(output)
    }
}
```

## Running the Crawl

Use `CrawlEngine::builder()` to configure and launch:

```rust
#[tokio::main]
async fn main() -> Result<(), KumoError> {
    CrawlEngine::builder()
        .concurrency(5)                                                // parallel requests
        .middleware(DefaultHeaders::new().user_agent("my-crawler/1.0")) // set application User-Agent
        .store(JsonlStore::new("quotes.jsonl")?)                       // write to JSONL
        .run(QuotesSpider)
        .await?;
    Ok(())
}
```

This crawls all pages, writes each `Quote` as a JSON line to `quotes.jsonl`, and exits when the frontier is empty.

## Polite Crawling

For production crawls, configure per-domain limits so Kumo does not treat every
URL as one global queue:

```rust
use std::time::Duration;
use kumo::prelude::*;

CrawlEngine::builder()
    .concurrency(16)
    .max_pages(10_000)
    .max_duration(Duration::from_secs(60 * 60))
    .politeness(
        PolitenessPolicy::new()
            .per_domain_concurrency(2)
            .per_domain_delay(Duration::from_millis(500)),
    )
    .fingerprint_policy(FingerprintPolicy::default().strip_tracking_params(true))
    .run(QuotesSpider)
    .await?;
```

The scheduler handles request priority, per-domain delay, delayed retries,
fingerprint-based deduplication, crawl budgets, and crawl stats. Inspect
`stats.stop_reason` after `run()` or `run_all()` to see whether a crawl ended
because the frontier was exhausted, it was interrupted, or a configured budget
was reached. Convert stats into `CrawlReport` and call `to_json_string_pretty()`
when production jobs need to save a crawl summary.

For a fuller production-style setup with `Retry-After` aware retries,
`FileFrontier` resume state, metrics, robots.txt, and JSONL storage, see
[`production_crawler.rs`](https://github.com/wihlarkop/kumo/blob/main/examples/production_crawler.rs).

## What's Next?

- [Spiders](spiders.md) - full Spider trait API, lifecycle hooks, error handling
- [Extractors](extractors.md) - CSS, XPath, Regex, JSONPath, `#[derive(Extract)]`, LLM, and unstructured text
- [Stores](stores.md) - JSONL, JSON, CSV, PostgreSQL, SQLite, MySQL, Cloud
- [Middleware](middleware.md) - rate limiting, auto-throttle, retry, proxy rotation
- [Examples](examples.md) - runnable recipes and walkthroughs
- [Feature Flags](feature-flags.md) - optional features, MSRV boundaries, and `0.5.0` vs. `main`
