---
description: Install kumo and write your first Rust web spider in minutes - step-by-step guide with a complete working example.
---

# Getting Started

## Prerequisites

- **Rust 1.94+** (stable toolchain, Rust 2024 edition) declared in `Cargo.toml` (`rust-version = "1.94"`) for core `kumo` and standard features (isolated downstream consumer smoke and minimum-toolchain verification are tracked in [#128](https://github.com/wihlarkop/kumo/issues/128) and [#136](https://github.com/wihlarkop/kumo/issues/136) and deferred to final QA)
  - **Optional `stealth` feature:** In published `kumo 0.5.0`, the manifest requires `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"` (locked at `5.3.0` and `GPL-3.0` `2.2.6` in the `kumo-v0.5.0` repository `Cargo.lock`); because all compatible `wreq 5.x` and `wreq-util 2.x` releases are yanked on crates.io, Cargo's dependency resolver will not select them in a fresh downstream project without an existing lockfile pinning those versions. On `main` (unreleased), `stealth` requires non-yanked `wreq = "^0.16.5"` and `wreq-util = "^0.2.1"` (`Apache-2.0`), which declare `rust-version = "1.98"` (target MSRV **Rust 1.98+**, pending isolated downstream verification), plus **cmake** and **nasm** to build BoringSSL.
  - **`derive` feature (`kumo-derive`):** `kumo-derive/Cargo.toml` declares `rust-version = "1.85"`. The earlier pinned Git revision `2b1987fb6536e83ab9d4344d8d67b3bf382402c1` still contains Rust 1.88+ `if let` chains; PR [#197](https://github.com/wihlarkop/kumo/pull/197) removed them from current `main`. Standalone Rust 1.85 compilation and downstream verification remain deferred. The coordinated `kumo-derive 0.2.0` / core `kumo 0.6.0` publication compatibility blocker remains tracked separately in [#161](https://github.com/wihlarkop/kumo/issues/161); core `kumo` targets Rust **1.94+**. In published `kumo 0.5.0` (`kumo-derive 0.1.3`), generated macro code emits `::async_trait::async_trait` (and `::serde_json::*` when `llm_fallback` is used), so keep `async-trait` (and `serde_json` for `llm_fallback`) in direct `[dependencies]`. On unreleased `main` (planned coordinated `kumo 0.6.0` / `kumo-derive 0.2.0`), [#189](https://github.com/wihlarkop/kumo/pull/189) routed macro expansion through `::kumo::__private`, so `#[derive(Extract)]` no longer requires `serde_json` in direct `[dependencies]` (`impl Spider` still uses `#[async_trait::async_trait]`).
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

### Unreleased `main` (Pinned Revision; Planned `kumo 0.6.0` / `kumo-derive 0.2.0`)

To test unreleased `main` features before the next crates.io release (for example, expanded `#[derive(Extract)]` types or `#189` macro hygiene without direct `serde_json`):

```toml
[dependencies]
kumo = { git = "https://github.com/wihlarkop/kumo", rev = "2b1987fb6536e83ab9d4344d8d67b3bf382402c1", features = ["derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

Note: `features = ["derive"]` does **not** enable `stealth`. Using `stealth` on `main` requires adding `"stealth"` to `features`, installing `cmake` and `nasm`, and targeting **Rust 1.98+**.

`kumo` (`0.5.0` on crates.io and in `main`'s manifest) and its companion procedural-macro crate `kumo-derive` (`0.1.3` on crates.io and in `main`'s manifest) are versioned and published independently. Enabling `features = ["derive"]` on `kumo` selects the compatible `kumo-derive` release and re-exports the `Extract` derive macro in `kumo::prelude::*`. Standalone downstream consumer verification of these installation recipes remains **unverified** (including for recipes that omit `stealth`) and is tracked in [#128](https://github.com/wihlarkop/kumo/issues/128), deferred to final QA.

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
