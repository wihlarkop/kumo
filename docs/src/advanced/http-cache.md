# HTTP Cache

The engine's managed standard HTTP and per-request proxy path bypasses the
disk cache, including when `.http_cache(...)` is configured. The legacy
format lacks a verifiable redirect policy history and the representation
needed to replay the effective URL and headers. Managed HTTP reads and
writes none of those entries.

Opaque backends and direct uses of `CachingFetcher` retain the legacy cache.
This can skip repeated network fetches during development.

## Usage

```rust
CrawlEngine::builder()
    .http_cache("./cache")          // cache responses in ./cache directory
    .run(MySpider)
    .await?;
```

Responses are stored by URL hash. On subsequent runs, cached responses are served from disk instantly.

Only `GET` responses are cached. Requests with bodies or non-GET methods bypass
the cache so one request variant cannot be accidentally replayed for another.
Binary responses also bypass cache writes.

When `browser_fallback(...)` is enabled, the cache wraps the full fetcher. If a
URL falls back to the browser and returns rendered HTML, that rendered response
is what later cache hits replay. Disable the cache for production crawls that
must re-evaluate whether a page still needs browser rendering.

## TTL

Set a maximum cache age:

```rust
CrawlEngine::builder()
    .http_cache("./cache")
    .cache_ttl(Duration::from_secs(60 * 60))   // expire entries after 1 hour
    .run(MySpider)
    .await?;
```

Expired entries are refetched and the cache is updated.

## When to Use

- **Development** — iterate on selectors without network requests
- **Re-processing** — re-run `parse()` logic on already-fetched pages
- **Rate-limited targets** — reduce the number of live requests

!!! warning
    Do not use the HTTP cache in production crawls that need fresh data — cached responses bypass your crawl delay and auto-throttle.

