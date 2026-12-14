<p align="center">
  <img src="assets/logo.png" alt="Kumo logo" width="160">
</p>

# Kumo

[![CI](https://github.com/wihlarkop/kumo/actions/workflows/ci.yml/badge.svg)](https://github.com/wihlarkop/kumo/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/kumo.svg)](https://crates.io/crates/kumo)
[![docs.rs](https://docs.rs/kumo/badge.svg)](https://docs.rs/kumo)
[![Documentation](https://img.shields.io/badge/docs-kumo.wihlarkop.com-blue)](https://kumo.wihlarkop.com)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/wihlarkop/kumo/blob/main/LICENSE)

**Scrapy for Rust.** An async web crawling and extraction framework built on Tokio.

Define a spider, control how pages are fetched and scheduled, extract the data you need, and send results to files, databases, or object storage. Optional features let you add browser automation, LLM extraction, distributed frontiers, and telemetry without enabling them all by default.

[Documentation](https://kumo.wihlarkop.com) · [Examples](https://github.com/wihlarkop/kumo/tree/main/examples) · [API reference](https://docs.rs/kumo) · [Changelog](https://kumo.wihlarkop.com/changelog/)

## Installation

This README describes the **Kumo 0.6** source and API line. Use the registry recipe below once `0.6.0` is available on [crates.io](https://crates.io/crates/kumo).

```toml
[dependencies]
kumo = "0.6"
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

Before registry publication, replace the `kumo` dependency with a path to your local checkout:

```toml
kumo = { path = "/path/to/kumo" }
```

For typed extraction, enable `derive` on the same Kumo dependency (do not add `kumo-derive` separately). The 0.6 line uses `kumo-derive 0.2` and generated code needs no direct `async-trait` or `serde_json` dependency; keep `async-trait` for your own `impl Spider`.

Existing 0.5 users: see the [0.5.0 README](https://github.com/wihlarkop/kumo/blob/kumo-v0.5.0/README.md) and [installation guide](https://kumo.wihlarkop.com/getting-started/) for version-specific recipes. Published 0.5 uses derive 0.1.3, with different macro dependency requirements.

### Rust requirements

| Component | Minimum Rust |
| --- | --- |
| Core Kumo | 1.94 |
| Standalone `kumo-derive` | 1.85 |
| Optional `stealth` feature | 1.98, plus CMake and NASM |

These floors were verified for scoped pre-versioned configurations, not every possible feature combination. See the [feature guide](https://kumo.wihlarkop.com/feature-flags/) and [QA evidence](https://github.com/wihlarkop/kumo/pull/216#issuecomment-7675466928) for details.

## Quick start

A spider that extracts quotes, follows pagination, and writes JSONL output using the 0.6 API:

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

        let next = res.css("li.next a").first()
            .and_then(|el| el.attr("href"))
            .map(|href| res.urljoin(&href));

        let mut output = Output::new().items(quotes);
        if let Some(url) = next { output = output.follow(url); }
        Ok(output)
    }
}

#[tokio::main]
async fn main() -> Result<(), KumoError> {
    CrawlEngine::builder()
        .concurrency(5)
        .middleware(DefaultHeaders::new().user_agent("my-crawler/1.0"))
        .store(JsonlStore::new("quotes.jsonl")?)
        .run(QuotesSpider)
        .await?;
    Ok(())
}
```

For more runnable examples, see the [examples directory](https://github.com/wihlarkop/kumo/tree/main/examples) and [example guide](https://kumo.wihlarkop.com/examples/).

## Features

| Area | Capabilities |
| --- | --- |
| Crawling | Tokio-native engine, bounded concurrency, multiple spiders, item streaming, request priority and link/sitemap discovery |
| Politeness | Robots.txt and crawl delays, per-domain concurrency, rate limiting, auto-throttle, retries with Retry-After, proxy and user-agent rotation |
| Extraction | CSS, regex, optional XPath and JSONPath, typed `#[derive(Extract)]`, schema-guided LLM extraction |
| Storage | JSONL, JSON, CSV, stdout, optional PostgreSQL, SQLite, MySQL, S3, GCS and Azure; filter and deduplicate items with pipelines |
| Frontiers | In-memory scheduling, optional file-backed and Redis frontiers, lease-backed recovery for supported storage pairings |
| Fetching | Standard HTTP, optional Chromium browser and TLS/HTTP2 fingerprint profiles |
| Observability | Typed events, async hooks, crawl reports, periodic metrics and optional OpenTelemetry export |

Engine-managed standard HTTP applies scope, robots and hostname admission checks per hop, and bypasses the legacy disk HTTP cache. Customized, direct, browser, fallback and stealth clients have different enforcement boundaries; see [production crawling](https://kumo.wihlarkop.com/advanced/production-crawling/).

### Optional features

| Enable | Use for |
| --- | --- |
| `derive` | Typed extraction via procedural macros |
| `xpath`, `jsonpath` | XPath or JSONPath selectors |
| `claude`, `openai`, `gemini`, `ollama` | LLM extraction providers |
| `browser`, `stealth` | Chromium browsing and optional HTTP fingerprint profiles |
| `persistence`, `redis-frontier` | Persistent and distributed frontiers |
| `sqlite`, `postgres`, `mysql` | Database stores |
| `cloud`, `cloud-s3`, `cloud-gcs`, `cloud-azure` | Object storage |
| `otel` | OpenTelemetry export |

See the [complete feature guide](https://kumo.wihlarkop.com/feature-flags/) for dependencies and recipes. The published 0.5.0 stealth dependency ranges are yanked; fresh registry resolution requires the updated 0.6 dependency graph or a compatible existing lockfile. Direct object-store consumers should match the Kumo version: `object_store 0.14` for 0.6, `0.13` for 0.5.

### Durable crawling

In the 0.6 line, lease-backed built-in `FileFrontier` and `RedisFrontier` support concrete `PostgresStore` and `SqliteStore` directly or through the managed store buffer. Other stores, custom lease-enabled frontiers, and `.stream()` are rejected for lease-backed crawls; the default in-memory frontier retains store compatibility.

Use file-backed SQLite when output must survive restarts. The acknowledgement boundary is not an exactly-once delivery or universal power-loss durability guarantee. See [frontiers](https://kumo.wihlarkop.com/frontier/) and [stores](https://kumo.wihlarkop.com/stores/) for recovery and migration.

## Documentation

- **Start:** [Getting started](https://kumo.wihlarkop.com/getting-started/) · [Feature flags](https://kumo.wihlarkop.com/feature-flags/) · [Spiders](https://kumo.wihlarkop.com/spiders/)
- **Extract:** [Extractors](https://kumo.wihlarkop.com/extractors/) · [Derive macros](https://kumo.wihlarkop.com/derive/)
- **Operate:** [Middleware](https://kumo.wihlarkop.com/middleware/) · [Stores](https://kumo.wihlarkop.com/stores/) · [Production crawling](https://kumo.wihlarkop.com/advanced/production-crawling/) · [Reports and diagnosis](https://kumo.wihlarkop.com/advanced/production-reports/)
- **Learn:** [Examples](https://kumo.wihlarkop.com/examples/) · [Streaming](https://kumo.wihlarkop.com/advanced/stream/) · [Changelog](https://kumo.wihlarkop.com/changelog/)

## Benchmarks

The [benchmark suite](https://github.com/wihlarkop/kumo/tree/main/benchmark) contains methodology, fixtures and harness scripts. Historical cross-framework figures are being reconciled in [#101](https://github.com/wihlarkop/kumo/issues/101); they are not current verified rankings.

## Contributing and security

See [CONTRIBUTING.md](https://github.com/wihlarkop/kumo/blob/main/CONTRIBUTING.md) for development and pre-commit guidance, and [SECURITY.md](https://github.com/wihlarkop/kumo/blob/main/SECURITY.md) for responsible vulnerability reporting.

## License

[MIT](https://github.com/wihlarkop/kumo/blob/main/LICENSE).
