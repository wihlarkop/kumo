---
description: kumo is an async web crawling and extraction framework for Rust — Scrapy for Rust: lightweight, fast, reliable, and developer-friendly.
---

# kumo

[![CI](https://github.com/wihlarkop/kumo/actions/workflows/ci.yml/badge.svg)](https://github.com/wihlarkop/kumo/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/kumo.svg)](https://crates.io/crates/kumo)
[![docs.rs](https://docs.rs/kumo/badge.svg)](https://docs.rs/kumo)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/wihlarkop/kumo/blob/main/LICENSE)

**Scrapy for Rust** — a lightweight, fast, reliable, and developer-friendly async web crawling and extraction framework.

**kumo** (Japanese for *spider* / *cloud*) gives you a trait-based, Tokio-native API for building spiders that fetch pages with bounded concurrency, apply existing scheduling/preflight robots and politeness policies (redirect-hop and backend parity tracked in [#132](https://github.com/wihlarkop/kumo/issues/132)), extract structured, semi-structured, or unstructured data, and write results to files, databases, or cloud object storage.

## Capabilities at a Glance

- **Crawling & Politeness:** Tokio `CrawlEngine` (`run()`, `run_all()`, `stream()`), per-domain `PolitenessPolicy`, `robots.txt` with `Crawl-delay`, `RateLimiter`, `AutoThrottle`, `StatusRetry`, `ProxyRotator`, `LinkExtractor`, `SitemapSpider`, Bloom filter dedup, and disk `.http_cache(dir)`.
- **Extraction (Structured, Semi-Structured & Unstructured):**
  - *Structured:* `#[derive(Extract)]` (`derive`), JSONPath (`jsonpath`), and schema-guided LLM extraction (`claude`, `openai`, `gemini`, `ollama`).
  - *Semi-structured:* CSS selectors (`res.css(...)`) and XPath (`xpath`) for HTML/XML.
  - *Unstructured:* raw text or binary response access (`res.text() -> Option<&str>`, `res.bytes() -> &[u8]`), element text (`el.text()`), regex (`res.re(...)`, `el.re_first(...)`), and schema-guided LLM extraction from unstructured source content.
- **Storage, Frontiers & Observability:** `JsonlStore`, `JsonStore`, `CsvStore`, `StdoutStore`, `PostgresStore`, `SqliteStore`, `MySqlStore`, `CloudStore`, `FileFrontier` (`persistence`), `RedisFrontier` (`redis-frontier`), headless Chromium (`browser`), TLS/HTTP2 spoofing (`stealth`), `CrawlEvent`, `CrawlHook`, `CrawlReport`, and OpenTelemetry (`otel`).

> **Benchmarks:** Methodology and harness scripts live in [`benchmark/`](https://github.com/wihlarkop/kumo/tree/main/benchmark). Historical cross-framework snapshot numbers conflicted with the committed local baseline and are undergoing provenance reconciliation in [#101](https://github.com/wihlarkop/kumo/issues/101).

## Quick Install

Published on crates.io as **`kumo 0.5.0`** (with companion **`kumo-derive 0.1.3`**):

```toml
[dependencies]
kumo = "0.5"
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

Core `kumo` declares `rust-version = "1.94"` (isolated downstream consumer and MSRV verification remain unverified and are tracked in [#128](https://github.com/wihlarkop/kumo/issues/128) and [#136](https://github.com/wihlarkop/kumo/issues/136), deferred to final QA, including for recipes that omit `stealth`). See [Getting Started](getting-started.md) and [Feature Flags](feature-flags.md) for `kumo-derive` versioning, optional feature MSRV/resolver caveats, and the difference between published `kumo 0.5.0` and unreleased `main`.

## 30-Second Example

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

[Get started ->](getting-started.md){ .md-button .md-button--primary }
[Feature flags ->](feature-flags.md){ .md-button }
