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
| `cloud` | `object_store` (`^0.13.2` in `0.5.0`; `^0.14.2` on `main`) | `CloudStore` — backend-agnostic cloud storage (`LocalFileSystem` + `InMemory` included)³ |
| `cloud-s3` | `cloud`, `object_store/aws` | Adds Amazon S3 backend support to `CloudStore`³ |
| `cloud-gcs` | `cloud`, `object_store/gcp` | Adds Google Cloud Storage backend support to `CloudStore`³ |
| `cloud-azure` | `cloud`, `object_store/azure` | Adds Azure Blob Storage backend support to `CloudStore`³ |
| `persistence` | — | `FileFrontier` — file-backed URL frontier that survives restarts |
| `redis-frontier` | `redis` | `RedisFrontier` — distributed URL frontier via Redis |
| `otel` | `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp`, `tracing-opentelemetry` (`+ tracing-subscriber` on `main`) | OTLP/gRPC export of trace spans in `0.5.0` (`+` live production metrics on `main` / unreleased) |

> ¹ The `stealth` feature compiles BoringSSL from source and requires **cmake** and **nasm** on the build machine. In published `kumo 0.5.0` on crates.io, `Cargo.toml` requires `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"` (locked at `5.3.0` and `GPL-3.0` `2.2.6` in the `kumo-v0.5.0` repository `Cargo.lock`). Because all compatible `wreq 5.x` and `wreq-util 2.x` releases are yanked on crates.io, Cargo's resolver will not select them during a fresh downstream dependency resolution (`kumo = { version = "0.5", features = ["stealth"] }` will fail to resolve `wreq`/`wreq-util` unless an existing `Cargo.lock` already pins those yanked versions). On `main` (unreleased), `stealth` uses non-yanked `wreq = "^0.16.5"` (`0.16.5` in `Cargo.lock`) and `wreq-util = "^0.2.1"` (`0.2.1` in `Cargo.lock`, `Apache-2.0`) and targets **Rust 1.98+** (pending final isolated verification), while core `kumo` declares `rust-version = "1.94"`. Note that browser JavaScript stealth patches (`BrowserConfig::stealth()`) only require `features = ["browser"]`, not `stealth`. See [Stealth Mode](advanced/stealth.md) for details.
>
> ² `kumo` (`0.5.0`) and `kumo-derive` (`0.1.3`) are versioned independently; enable `features = ["derive"]` on `kumo` rather than adding `kumo-derive` directly. Published `kumo-derive 0.1.3` supports `String` and `Option<String>` fields (numeric/boolean scalars, `Vec<T>`, and nested `Extract` structs on `main` are unreleased). In addition, `kumo-derive/Cargo.toml` currently declares `rust-version = "1.85"` while `main` uses Rust 1.88+ `if let` chains, and generated code references `::async_trait::async_trait` (plus `::serde_json::*` for `llm_fallback`); keep `async-trait`, `serde` (`features = ["derive"]`), and `serde_json` (when using `llm_fallback`) in your direct `[dependencies]` and target `kumo`'s Rust **1.94+** MSRV until [#161](https://github.com/wihlarkop/kumo/issues/161) is resolved.
>
> ³ When constructing `CloudStore` backends (`LocalFileSystem`, `AmazonS3Builder`, `GoogleCloudStorageBuilder`, `MicrosoftAzureBuilder`), add a direct `object_store` dependency matching your `kumo` source: `object_store = "0.13"` for published `kumo 0.5.0` (with matching provider features such as `aws`, `gcp`, or `azure`), or `object_store = "0.14"` when building against `main`.

## Published `0.5.0` vs. Current `main`

The latest crates.io release is **`kumo 0.5.0`** (with **`kumo-derive 0.1.3`**). Several features and dependency updates merged on `main` (and referenced under `0.5.1` / `0.5.2` / `Unreleased` in the repository changelog) have **not** been published to crates.io yet. Standalone downstream consumer compilation and MSRV verification across feature combinations are tracked in [#128](https://github.com/wihlarkop/kumo/issues/128) and [#136](https://github.com/wihlarkop/kumo/issues/136) and deferred to final QA:

- **Available in published `kumo 0.5.0`:** core `Spider` / `CrawlEngine::run` / `run_all` / `stream`, CSS / Regex / `xpath` / `jsonpath` selectors, `LinkExtractor`, `SitemapSpider`, `DefaultHeaders` / `RateLimiter` / `AutoThrottle` / `StatusRetry` / `ProxyRotator` / `UserAgentRotator`, `JsonlStore` / `JsonStore` / `CsvStore` / `StdoutStore` / `PostgresStore` / `SqliteStore` / `MySqlStore` / `CloudStore` (`object_store ^0.13.2`), `MemoryFrontier` / `FileFrontier` (`queue.json` + `seen.json`) / `RedisFrontier`, `PolitenessPolicy`, `FingerprintPolicy`, `CrawlStats` / `CrawlReport`, `CrawlEvent`, `CrawlHook`, HTTP cache, `otel` trace span export, and `#[derive(Extract)]` for `String` and `Option<String>` (`kumo-derive 0.1.3`).
- **On `main` only (unreleased on crates.io):** `CssSelector::parse` / `css_with`, `store_buffer` / `StoreBufferConfig` / `CrawlReport::store`, `browser_fallback` / `browser_fallback_on`, `stats_checkpoint` / `stats_checkpoint_interval`, `CrawlReport::timings` / `retry_summary()`, `Frontier` lease/dead-letter methods (`leases.json`, `dead_letters.json`, Redis leases/priority zset), `ProxyRotator` cooldown and `circuit_health()`, live `otel` production metrics, `object_store ^0.14.2`, `wreq ^0.16.5` / `wreq-util ^0.2.1` (`stealth` Rust 1.98+ target), and `#[derive(Extract)]` support for numeric scalars, `bool`, `Vec<T>`, and nested `Extract` structs.

## Common Combinations

### Data science / scripting

```toml
[dependencies]
kumo = { version = "0.5", features = ["sqlite", "derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
# Required when using #[extract(llm_fallback = "...")] until #161 is resolved:
# serde_json = "1"
```

### Production crawl

```toml
[dependencies]
kumo = { version = "0.5", features = ["postgres", "redis-frontier", "otel"] }
```

### Cloud storage

When instantiating `object_store` backends in your code, include a matching direct `object_store` dependency (`"0.13"` for published `kumo 0.5.0`; `"0.14"` on `main`):

```toml
# Write to S3 (published kumo 0.5.0)
[dependencies]
kumo = { version = "0.5", features = ["cloud-s3"] }
object_store = { version = "0.13", features = ["aws"] }

# Write to GCS (published kumo 0.5.0)
[dependencies]
kumo = { version = "0.5", features = ["cloud-gcs"] }
object_store = { version = "0.13", features = ["gcp"] }

# Write to Azure Blob (published kumo 0.5.0)
[dependencies]
kumo = { version = "0.5", features = ["cloud-azure"] }
object_store = { version = "0.13", features = ["azure"] }
```

### LLM extraction

```toml
# Cloud provider
kumo = { version = "0.5", features = ["claude"] }

# Local model
kumo = { version = "0.5", features = ["ollama"] }
```

### Full-stack (published `kumo 0.5.0`)

```toml
[dependencies]
kumo = { version = "0.5", features = [
    "derive", "xpath", "jsonpath",
    "browser",
    "claude",
    "postgres", "redis-frontier",
    "cloud-s3",
    "otel",
] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
object_store = { version = "0.13", features = ["aws"] }
```

> **Why `stealth` is omitted from the published `0.5.0` full-stack recipe:** Published `kumo 0.5.0` requires `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"`, whose compatible releases are yanked on crates.io and cannot be selected in a fresh dependency resolution. To use `stealth` with the non-yanked `wreq 0.16.5` / `wreq-util 0.2.1` migration before the next crates.io release, build from an unreleased `main` checkout or pinned git revision on Rust **1.98+** (see [Stealth Mode](advanced/stealth.md); isolated downstream verification is pending final QA).

## Release Documentation & Version Review Gate

Before tagging or publishing a new `kumo` (`kumo-vX.Y.Z`) or `kumo-derive` (`kumo-derive-vX.Y.Z`) release, maintainers must complete this manual verification checklist (no automated release or auto-merge):

1. **Registry & manifest parity:** Confirm `Cargo.toml` (`kumo`), `kumo-derive/Cargo.toml`, and `Cargo.lock` match the intended release versions, and if `kumo` requires new `kumo-derive` functionality, verify the new `kumo-derive` version is published on crates.io before releasing `kumo`.
2. **Installation snippet sweep:** Search `README.md`, `docs/src/**/*.md`, and `examples/` for `kumo =` and `version =` to ensure copy-paste installation snippets match the latest published crates.io release and do not advertise unpublished versions or unreleased APIs as already on crates.io.
3. **Feature & MSRV accuracy:** Verify every `[features]` entry in `Cargo.toml` matches `docs/src/feature-flags.md`, and confirm core `rust-version`, optional feature MSRV exceptions (such as `stealth` Rust 1.98+), and `kumo-derive` MSRV statements match actual manifest and dependency requirements.
4. **User-Agent & example check:** Confirm documentation and `examples/*.rs` use realistic application-specific User-Agent strings (such as `"my-crawler/1.0"`) rather than stale `kumo/0.x` version strings, and verify downstream consumer compatibility (#128) during final QA.

