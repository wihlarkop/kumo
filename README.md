# kumo

[![CI](https://github.com/wihlarkop/kumo/actions/workflows/ci.yml/badge.svg)](https://github.com/wihlarkop/kumo/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/kumo.svg)](https://crates.io/crates/kumo)
[![docs.rs](https://docs.rs/kumo/badge.svg)](https://docs.rs/kumo)
[![Docs](https://img.shields.io/badge/docs-kumo.wihlarkop.com-blue)](https://kumo.wihlarkop.com)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/wihlarkop/kumo/blob/main/LICENSE)

<p align="center">
  <img src="assets/logo.png" alt="kumo logo" width="200">
</p>

**Scrapy for Rust** — a lightweight, fast, reliable, and developer-friendly async web crawling and extraction framework.

**kumo** (Japanese for *spider* / *cloud*) gives you a trait-based, Tokio-native API for building spiders that fetch pages with bounded concurrency, apply scheduling and robots policies, including per-hop checks for engine-managed standard HTTP, extract structured, semi-structured, or unstructured data, and persist results to files, databases, or object storage.

## Capabilities

### Crawling, Politeness & Scheduling
- **Async-first engine** — Tokio-based `CrawlEngine` with bounded concurrency (`JoinSet`), `run()`, `run_all()` for multi-spider crawls, and `stream()` for real-time item consumption
- **Politeness & robots.txt** — per-domain concurrency and delay (`PolitenessPolicy`), plus cached `robots.txt` enforcement with `Crawl-delay` support (enabled by default)
- **Middleware & retries** — `DefaultHeaders`, `UserAgentRotator`, `ProxyRotator`, token-bucket `RateLimiter`, EWMA `AutoThrottle`, and `StatusRetry` with `Retry-After` and exponential backoff
- **Request & link control** — `CrawlRequest` priority, method/body, headers, metadata, and `dont_filter`; `LinkExtractor` with allow/deny regexes, domain scoping, and `restrict_css`; `SitemapSpider` for `sitemap.xml` and sitemap indexes
- **Deduplication & caching** — Bloom filter URL deduplication and disk-backed `.http_cache(dir)` with optional TTL for eligible opaque fetchers. Managed standard HTTP bypasses the disk cache

### Extraction (Structured, Semi-Structured & Unstructured)
- **Structured** — `#[derive(Extract)]` macro (`derive` feature), JSONPath (`jsonpath` feature), and schema-guided LLM extraction (`claude`, `openai`, `gemini`, `ollama` features)
- **Semi-structured** — CSS selectors (`res.css(...)` via `scraper`) and XPath selectors (`xpath` feature) for HTML/XML documents
- **Unstructured** — raw text or binary response access (`res.text() -> Option<&str>`, `res.bytes() -> &[u8]`), element text (`el.text()`), regex extraction (`res.re(...)`, `el.re_first(...)`), and schema-guided LLM extraction from unstructured source content

### Storage, Frontiers & Observability
- **Pluggable stores & pipelines** — `JsonlStore`, `JsonStore`, `CsvStore`, `StdoutStore`, `PostgresStore`, `SqliteStore`, `MySqlStore`, `CloudStore` (S3, GCS, Azure), and item pipelines (`FilterPipeline`, `RequireFields`, `DropDuplicates`)
- **Frontiers & recovery** — in-memory frontier, file-backed `FileFrontier` (`persistence` feature), and distributed `RedisFrontier` (`redis-frontier` feature)
- **Browser & stealth fetchers** — headless Chromium via `chromiumoxide` (`browser` feature) and HTTP TLS/HTTP2 fingerprint spoofing (`stealth` feature; see version/MSRV caveats below)
- **Observability** — typed `CrawlEvent` signals, async `CrawlHook` extension points, `CrawlStats` / `CrawlReport`, periodic metrics logging, and OpenTelemetry OTLP/gRPC export (`otel` feature)

On unreleased `main`, lease-backed `FileFrontier` and `RedisFrontier` crawls
support the concrete `PostgresStore` and `SqliteStore`, directly or with Kumo's
managed store buffer. Other stores, custom lease-enabled frontiers, and
`.stream()` are rejected for lease-backed crawls; the default in-memory
frontier remains compatible with every store.
Use a file-backed SQLite database when output must persist across restarts.
This is backend acknowledgement, not exactly-once delivery or a universal
power-loss durability guarantee. See [Frontiers](docs/src/frontier.md) and
[Stores](docs/src/stores.md) for configuration and recovery details.

## Performance & Benchmarks

Benchmark methodology, fixtures, and harness scripts live in [`benchmark/`](https://github.com/wihlarkop/kumo/tree/main/benchmark). Historical cross-framework snapshot numbers previously shown here conflicted with the committed local baseline and are undergoing provenance reconciliation in [#101](https://github.com/wihlarkop/kumo/issues/101); avoid treating older snapshots as current cross-framework rankings until verified reruns are published.

## Installation

Add `kumo` (latest published release: **`0.5.0`**) and its required runtime/trait dependencies to `Cargo.toml`:

```toml
[dependencies]
kumo = "0.5"
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

To use `#[derive(Extract)]` with published **`kumo 0.5.0`** (which pulls in published **`kumo-derive 0.1.3`**; do not depend on `kumo-derive` directly):

```toml
[dependencies]
kumo = { version = "0.5", features = ["derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
# Required on published kumo 0.5.0 when using #[extract(llm_fallback = "...")]:
# serde_json = "1"
```

> **Published `0.5.0` vs. Unreleased `main` (Planned `0.6.0`):**
> - **Crates.io & manifest versions:** `kumo 0.5.0` and `kumo-derive 0.1.3` are the latest published crates.io releases (and are still the versions declared in `main`'s manifests). Coordinated `kumo 0.6.0` / `kumo-derive 0.2.0` releases are **planned** and unreleased.
> - **MSRV & downstream QA:** Core `kumo` declares `rust-version = "1.94"`. Standalone downstream consumer smoke and MSRV verification remain **unverified** (tracked in [#128](https://github.com/wihlarkop/kumo/issues/128) and [#136](https://github.com/wihlarkop/kumo/issues/136) and deferred to final QA), including for recipes that omit `stealth`.
> - **`kumo-derive` capabilities & hygiene:** Published `kumo-derive 0.1.3` supports `String` and `Option<String>` fields and requires direct `async-trait` (plus `serde_json` for `llm_fallback`). On unreleased `main` (planned `0.2.0`), `#[derive(Extract)]` adds numeric scalars, `bool`, `Vec<T>`, and nested `Extract` structs, and routes macro expansions through `kumo::__private` ([#189](https://github.com/wihlarkop/kumo/pull/189)) so `serde_json` is no longer needed in direct `[dependencies]` (`impl Spider` still uses `#[async_trait::async_trait]`). `kumo-derive/Cargo.toml` declares `rust-version = "1.85"`. The earlier pinned Git revision `2b1987fb6536e83ab9d4344d8d67b3bf382402c1` still contains Rust 1.88+ `if let` chains; PR [#197](https://github.com/wihlarkop/kumo/pull/197) removed them from current `main`. Standalone Rust 1.85 compilation and downstream verification remain deferred. The coordinated `kumo-derive 0.2.0` / core `kumo 0.6.0` publication compatibility blocker remains tracked separately in [#161](https://github.com/wihlarkop/kumo/issues/161).
> - **Optional `stealth` feature:** Published `kumo 0.5.0` requires `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"`, whose compatible crates.io releases are yanked; fresh downstream resolution of `kumo = { version = "0.5", features = ["stealth"] }` will fail without an existing lockfile pinning them. On unreleased `main`, `stealth` uses non-yanked `wreq = "^0.16.5"` and `wreq-util = "^0.2.1"` (`Apache-2.0`), targets **Rust 1.98+**, and requires `cmake` and `nasm`.
> - **See [Getting Started](https://kumo.wihlarkop.com/getting-started/) and [Feature Flags](https://kumo.wihlarkop.com/feature-flags/)** for full recipes, `object_store` version alignment, and `main` migration notes.

## Quick Start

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

Browse runnable examples (production crawl controls, rate limiting, database stores, LLM extraction, browser mode, and selectors) in [`examples/`](https://github.com/wihlarkop/kumo/tree/main/examples) and [`examples/README.md`](https://github.com/wihlarkop/kumo/blob/main/examples/README.md).

## Documentation

Full documentation is hosted at **[kumo.wihlarkop.com](https://kumo.wihlarkop.com)**:

- [Getting Started](https://kumo.wihlarkop.com/getting-started/) — installation, prerequisites, and first spider
- [Feature Flags](https://kumo.wihlarkop.com/feature-flags/) — optional features, MSRV boundaries, and `0.5.0` vs. `main`
- [Spiders](https://kumo.wihlarkop.com/spiders/) — `Spider` trait, `CrawlEngine`, and stats
- [Extractors](https://kumo.wihlarkop.com/extractors/) — CSS, XPath, Regex, JSONPath, `#[derive(Extract)]`, LLM
- [derive(Extract)](https://kumo.wihlarkop.com/derive/) — macro attributes and field types
- [Middleware](https://kumo.wihlarkop.com/middleware/) — rate limiting, auto-throttle, retry, proxy rotation
- [Stores](https://kumo.wihlarkop.com/stores/) — JSONL, JSON, CSV, PostgreSQL, SQLite, MySQL, Cloud
- [Production Crawling](https://kumo.wihlarkop.com/advanced/production-crawling/) — baseline configuration, durable output, and recovery
- [Production Reports and Diagnosis](https://kumo.wihlarkop.com/advanced/production-reports/) — health signals, timings, and failure diagnosis
- [Advanced Topics](https://kumo.wihlarkop.com/advanced/stream/) — item stream, OpenTelemetry, stealth, browser, and more
- [Examples](https://kumo.wihlarkop.com/examples/) — walkthroughs and runnable recipes
- [Changelog](https://github.com/wihlarkop/kumo/blob/main/docs/src/changelog.md) — release history and unreleased changes

## Contributing & Security

See [`CONTRIBUTING.md`](https://github.com/wihlarkop/kumo/blob/main/CONTRIBUTING.md) for contributor guidelines and [`SECURITY.md`](https://github.com/wihlarkop/kumo/blob/main/SECURITY.md) for responsible vulnerability reporting.

For local pre-commit checks (`cargo fmt` and `cargo clippy`), you can install [lefthook](https://github.com/evilmartians/lefthook):

```bash
# macOS
brew install lefthook

# Windows
scoop install lefthook
# or: winget install lefthook

# Linux
curl -1sLf 'https://dl.lefthook.dev/setup.sh' | sh

# Activate the hooks
lefthook install
```

## License

[MIT](https://github.com/wihlarkop/kumo/blob/main/LICENSE)
