# Feature Flags

All optional capabilities in kumo are behind feature flags, so you only compile what you need.

## Reference Table

| Flag | Pulls in | Purpose |
|---|---|---|
| _(default)_ | — | CSS + regex selectors, all file stores, all middleware, HTTP cache, link extractor, sitemap spider |
| `derive` | `kumo-derive` (`0.1.3`) | `#[derive(Extract)]` for zero-boilerplate CSS extraction² |
| `jsonpath` | `jsonpath-rust` | JSONPath selector on `Response` |
| `xpath` | `sxd-xpath`, `sxd-document`, `sxd_html` | XPath selector on `Response` |
| `browser` | `chromiumoxide` (`+ futures` in published `0.5.0`) | Headless Chromium fetcher and `BrowserConfig::stealth()` JS anti-detection patches |
| `stealth` | `wreq`, `wreq-util` | HTTP-level TLS/HTTP2 fingerprint spoofing via BoringSSL¹ |
| `claude` | `llm` (`rig-core`, `schemars`) | `AnthropicClient` for LLM extraction |
| `openai` | `llm` (`rig-core`, `schemars`) | `OpenAiClient` for LLM extraction |
| `gemini` | `llm` (`rig-core`, `schemars`) | `GeminiClient` for LLM extraction |
| `ollama` | `llm` (`rig-core`, `schemars`) | `OllamaClient` for local LLM extraction |
| `llm` | `rig-core`, `schemars` | Base LLM traits (implied by all provider flags) |
| `postgres` | `sqlx`, `sqlx/postgres` (`+ sqlx/json` on `main`) | `PostgresStore` |
| `sqlite` | `sqlx`, `sqlx/sqlite` | `SqliteStore` |
| `mysql` | `sqlx`, `sqlx/mysql` | `MySqlStore` |
| `cloud` | `object_store` (`0.13.2` in `0.5.0`; `0.14.2` on `main`) | `CloudStore` — backend-agnostic cloud storage (`LocalFileSystem` + `InMemory` included) |
| `cloud-s3` | `cloud`, `object_store/aws` | Adds Amazon S3 backend support to `CloudStore` |
| `cloud-gcs` | `cloud`, `object_store/gcp` | Adds Google Cloud Storage backend support to `CloudStore` |
| `cloud-azure` | `cloud`, `object_store/azure` | Adds Azure Blob Storage backend support to `CloudStore` |
| `persistence` | — | `FileFrontier` — file-backed URL frontier that survives restarts |
| `redis-frontier` | `redis` | `RedisFrontier` — distributed URL frontier via Redis |
| `otel` | `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp`, `tracing-opentelemetry` (`+ tracing-subscriber` on `main`) | OTLP/gRPC export of all spans and metrics |

> ¹ The `stealth` feature compiles BoringSSL from source and requires **cmake** and **nasm** on the build machine. On `main` (for the next release), `stealth` uses `wreq 0.16.5` and `wreq-util 0.2.1` (`Apache-2.0`) and targets **Rust 1.98+** (pending final verification), while core `kumo` remains on **Rust 1.94+**. Published `kumo 0.5.0` on crates.io still locks legacy yanked `wreq 5.3.0` and `GPL-3.0` `wreq-util 2.2.6`. Note that browser JavaScript stealth patches (`BrowserConfig::stealth()`) only require `features = ["browser"]`, not `stealth`. See [Stealth Mode](advanced/stealth.md) for details.
>
> ² `kumo` (`0.5.0`) and `kumo-derive` (`0.1.3`) are versioned independently; enable `features = ["derive"]` on `kumo` rather than adding `kumo-derive` directly. Published `kumo-derive 0.1.3` supports `String` and `Option<String>` fields (numeric/boolean scalars, `Vec<T>`, and nested `Extract` structs on `main` are unreleased). In addition, `kumo-derive/Cargo.toml` currently declares `rust-version = "1.85"` while `main` uses Rust 1.88+ `if let` chains, and generated code references `::async_trait::async_trait` (plus `::serde_json::*` for `llm_fallback`); keep `async-trait` (and `serde_json` when using `llm_fallback`) in your dependencies and build with Rust **1.94+** until [#161](https://github.com/wihlarkop/kumo/issues/161) is resolved.

## Published `0.5.0` vs. Current `main`

The latest crates.io release is **`kumo 0.5.0`** (with **`kumo-derive 0.1.3`**). Several features and dependency updates merged on `main` (and referenced under `0.5.1` / `0.5.2` / `Unreleased` in the repository changelog) have **not** been published to crates.io yet:

- **Available in published `kumo 0.5.0`:** core `Spider` / `CrawlEngine::run` / `run_all` / `stream`, CSS / Regex / `xpath` / `jsonpath` selectors, `LinkExtractor`, `SitemapSpider`, `DefaultHeaders` / `RateLimiter` / `AutoThrottle` / `StatusRetry` / `ProxyRotator` / `UserAgentRotator`, `JsonlStore` / `JsonStore` / `CsvStore` / `StdoutStore` / `PostgresStore` / `SqliteStore` / `MySqlStore` / `CloudStore` (`object_store 0.13.2`), `MemoryFrontier` / `FileFrontier` (`queue.json` + `seen.json`) / `RedisFrontier`, `PolitenessPolicy`, `FingerprintPolicy`, `CrawlStats` / `CrawlReport`, `CrawlEvent`, `CrawlHook`, HTTP cache, `otel` trace export, and `#[derive(Extract)]` for `String` and `Option<String>` (`kumo-derive 0.1.3`).
- **On `main` only (unreleased on crates.io):** `CssSelector::parse` / `css_with`, `store_buffer` / `StoreBufferConfig` / `CrawlReport::store`, `browser_fallback` / `browser_fallback_on`, `stats_checkpoint` / `stats_checkpoint_interval`, `CrawlReport::timings` / `retry_summary()`, `Frontier` lease/dead-letter methods (`leases.json`, `dead_letters.json`, Redis leases/priority zset), `ProxyRotator` cooldown and `circuit_health()`, live `otel` metrics, `object_store 0.14.2`, `wreq 0.16.5` / `wreq-util 0.2.1` (`stealth` Rust 1.98+ target), and `#[derive(Extract)]` support for numeric scalars, `bool`, `Vec<T>`, and nested `Extract` structs.

## Common Combinations

### Data science / scripting

```toml
kumo = { version = "0.5", features = ["sqlite", "derive"] }
```

### Production crawl

```toml
kumo = { version = "0.5", features = ["postgres", "redis-frontier", "otel"] }
```

### Cloud storage

```toml
# Write to S3
kumo = { version = "0.5", features = ["cloud-s3"] }

# Write to GCS
kumo = { version = "0.5", features = ["cloud-gcs"] }

# Write to Azure Blob
kumo = { version = "0.5", features = ["cloud-azure"] }
```

### LLM extraction

```toml
# Cloud provider
kumo = { version = "0.5", features = ["claude"] }

# Local model
kumo = { version = "0.5", features = ["ollama"] }
```

### Full-stack

```toml
kumo = { version = "0.5", features = [
    "derive", "xpath", "jsonpath",
    "browser", "stealth",
    "claude",
    "postgres", "redis-frontier",
    "cloud-s3",
    "otel",
] }
```

## Release Documentation & Version Review Gate

Before tagging or publishing a new `kumo` (`kumo-vX.Y.Z`) or `kumo-derive` (`kumo-derive-vX.Y.Z`) release, maintainers must complete this manual verification checklist (no automated release or auto-merge):

1. **Registry & manifest parity:** Confirm `Cargo.toml` (`kumo`), `kumo-derive/Cargo.toml`, and `Cargo.lock` match the intended release versions, and if `kumo` requires new `kumo-derive` functionality, verify the new `kumo-derive` version is published on crates.io before releasing `kumo`.
2. **Installation snippet sweep:** Search `README.md`, `docs/src/**/*.md`, and `examples/` for `kumo =` and `version =` to ensure copy-paste installation snippets match the latest published crates.io release and do not advertise unpublished versions or unreleased APIs as already on crates.io.
3. **Feature & MSRV accuracy:** Verify every `[features]` entry in `Cargo.toml` matches `docs/src/feature-flags.md`, and confirm core `rust-version`, optional feature MSRV exceptions (such as `stealth` Rust 1.98+), and `kumo-derive` MSRV statements match actual manifest and dependency requirements.
4. **User-Agent & example check:** Confirm documentation and `examples/*.rs` use realistic application-specific User-Agent strings (such as `"my-crawler/1.0"`) rather than stale `kumo/0.x` version strings, and verify downstream consumer compatibility (#128) during final QA.

