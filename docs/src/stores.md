# Stores

Stores receive scraped items. Some write each item immediately; others buffer
items until `flush()`. Set a store with `.store()` on the engine builder. All
stores implement the `ItemStore` trait.

## Lease-backed output pairings _(unreleased on `main`)_

`FileFrontier` and `RedisFrontier` keep requests recoverable with leases. A
request is acknowledged only after its output has crossed the supported store
completion boundary. The initial supported matrix is:

| Frontier | Output | Mode | Result |
|---|---|---|---|
| Default `MemoryFrontier` | Any built-in or custom store | Direct or managed buffer | Supported; request state is not recovered after process exit. |
| Built-in `FileFrontier` or `RedisFrontier` | Concrete built-in `PostgresStore` or `SqliteStore` | Direct | Supported; the store operation must succeed before the lease is acknowledged. Use file-backed SQLite when output must persist across restarts. |
| Built-in `FileFrontier` or `RedisFrontier` | Concrete built-in `PostgresStore` or `SqliteStore` | Kumo-managed `.store_buffer()` | Supported; Kumo waits for the output completion barrier before acknowledging each request. Use file-backed SQLite when output must persist across restarts. |
| Built-in `FileFrontier` or `RedisFrontier` | MySQL, JSON, JSONL, CSV, cloud, stdout, or custom store | Any | Rejected during startup. |
| Built-in `FileFrontier` or `RedisFrontier` | `.stream()` channel | Stream | Rejected before the background crawl task starts. |
| Custom lease-enabled `Frontier` | Any store | Any | Rejected initially; Kumo cannot certify the custom lease persistence contract. |
| Custom pop-only `Frontier` | Any store | Direct or managed buffer | Existing behavior is preserved. |

The check recognizes the concrete built-in store value passed to `.store()`.
Wrapping or replacing it with a custom `ItemStore` is not recognized as a
supported pairing. If `.store()` is called more than once, the final setter
value is the one validated. Configuration errors are returned before the
engine starts its store worker, opens the spider, builds its fetcher, or seeds
requests. Constructors called by the application, such as `FileFrontier::open`
or `SqliteStore::connect`, may have already run.

The pairing check identifies the concrete `SqliteStore` type. An in-memory
SQLite URL is accepted as that type but does not retain output across process
exit; choose a file-backed URL for restart persistence.

Use a file-backed SQLite database or configure PostgreSQL, Redis, and their
storage according to the durability your deployment requires. A successful
database or frontier response is an acknowledgement under that backend's
settings. It is not a transaction spanning both systems and is not a universal
physical crash or power-loss guarantee. In-memory SQLite, volatile server
settings, and storage that does not survive restart do not provide persistent
output.

If output is committed but the process stops before the lease acknowledgement
is confirmed, the request can be recovered and run again. Store and lease
outcomes can also be unknown after a lost reply. These cases can produce
duplicate rows; use an application key or idempotent upsert if duplicates are
not acceptable. Direct output writes each item before its request settles, so
earlier items from a multi-item request may remain committed if a later write
fails. A managed SQL batch may contain items from several requests. If that
batch fails or its commit result is unknown, the affected requests remain
recoverable and replay may duplicate output. There is no cross-system atomic
commit or exactly-once guarantee. Item events and store queue/write counters are
not output commit receipts. A store or completion-barrier error is returned as
a crawl error; it is not treated as a successful terminal skip. If an output
write has started, the original lease remains for recovery instead of being
acknowledged or dead-lettered. If the lease has expired, the engine leaves
recovery to the frontier backend.

For lease-backed crawls that need recovery, migrate to a concrete PostgreSQL
or file-backed SQLite store. If output must stay in JSONL, CSV, cloud storage,
stdout, or a custom store, use the default in-memory frontier and accept that
the crawl queue is not recovered after process exit. Use `.run()` for durable
output; `ItemStream` does not acknowledge consumer-side persistence.

## File Stores (default, no feature flag)

### JsonlStore

One JSON object per line — most efficient for large crawls:

```rust
.store(JsonlStore::new("output.jsonl")?)
```

### JsonStore

Pretty-printed JSON array written atomically on crawl completion:

```rust
.store(JsonStore::new("output.json")?)
```

### CsvStore

CSV with headers derived from the item's field names:

```rust
.store(CsvStore::new("output.csv")?)
```

### StdoutStore

Prints each item as JSON to stdout — useful for debugging:

```rust
.store(StdoutStore)
// or just omit .store() — StdoutStore is the default
```

## Store Buffering and Backpressure _(unreleased on `main`)_

By default, request tasks write accepted items directly to the configured store.
This preserves simple ordering and reports direct store time under
`CrawlReport::timings.store`.

On `main` (unreleased; not yet in published `kumo 0.5.0`), for high-concurrency crawls or slow downstream stores, enable Kumo's bounded
store buffer:

```rust
use kumo::store::{StoreBufferConfig, StoreFailurePolicy};

CrawlEngine::builder()
    .concurrency(32)
    .store(JsonlStore::new("items.jsonl")?)
    .store_buffer(1_000, 100) // queue capacity, batch size, abort-on-error
    .run(MySpider)
    .await?;

CrawlEngine::builder()
    .store(JsonlStore::new("items.jsonl")?)
    .store_buffer_config(
        StoreBufferConfig::new(1_000, 100)
            .failure_policy(StoreFailurePolicy::Abort),
    )
    .run(MySpider)
    .await?;
```

Accepted items are queued into a background writer. If the queue is full,
request tasks wait for capacity, so store pressure is bounded instead of
growing memory without limit. The writer passes up to `batch_size` items to
`ItemStore::store_many()`.

The store-buffer failure policy is explicit and defaults to
`StoreFailurePolicy::Abort`. When the background writer observes a store error,
it records the first failure, stops accepting new items, and the crawl returns a
store error on flush or on the next store attempt. Kumo does not currently offer
a continue/drop policy because continuing after a failed write would need
durable retry or drop accounting to avoid silent item loss.

For non-lease crawls, custom stores do not need to change. `store_many()`
defaults to calling `store()` for each item, while stores that support efficient
batch writes can override it. Built-in file/stdout stores write batches under
one lock, and SQL stores write buffered batches with one transaction and one
multi-row insert statement per flushed batch.

With a supported lease-backed SQL pairing, queue acceptance alone does not
complete a request. Kumo waits for a barrier after the request's accepted
output; the background writer completes the batch write and store flush before
the lease is acknowledged. This can force partially filled batches to be
written sooner and reduce batching efficiency. A shared batch may include items
from other in-flight requests.

Final reports include `report.store`:

| Field | Meaning |
|---|---|
| `buffered` | Whether the bounded store buffer was enabled |
| `queue_capacity` | Configured maximum queued items |
| `batch_size` | Configured maximum write batch size |
| `queued` | Items accepted into the queue; not a commit acknowledgement |
| `written` | Items whose `store_many()` call succeeded; not proof of physical durability |
| `batches` | Non-empty `store_many()` calls |
| `failed_writes` | Items in batches that returned a store error |
| `failed_batches` | Non-empty `store_many()` calls that returned a store error |
| `queue_full_waits` | Times an item observed a full queue before waiting |
| `queue_wait` | Total time request tasks spent waiting to enqueue items |
| `queue_wait_max` | Longest enqueue wait for one item |
| `average_queue_wait_per_item()` | Average enqueue wait per queued item |
| `write` | Total time the writer spent inside store write attempts |
| `write_max` | Longest single batch write attempt |
| `average_write_per_batch()` | Average backend write time per batch attempt |
| `average_write_per_item()` | Average backend write time per written or failed item |

For `run_all()`, the store is shared by all registered spiders, so each returned
`CrawlStats` receives the same aggregate store-buffer counters.

## PostgreSQL

Requires `features = ["postgres"]`.

```toml
kumo = { version = "0.5", features = ["postgres"] }
```

```rust
let store = PostgresStore::builder("postgres://user:pass@localhost/mydb")
    .table("items")
    .connect()
    .await?;

.store(store)
```

The store creates the table if it does not exist. Each item is inserted as a JSONB row.
When `store_buffer()` is enabled, each flushed batch is inserted in one
transaction. PostgreSQL is in the initial supported set for lease-backed
frontiers. Backend settings still determine what a successful response survives.

## SQLite

Requires `features = ["sqlite"]`.

```toml
kumo = { version = "0.5", features = ["sqlite"] }
```

```rust
let store = SqliteStore::builder("sqlite://crawl.db?mode=rwc")
    .table("items")
    .connect()
    .await?;
.store(store)
```

When `store_buffer()` is enabled, each flushed batch is inserted in one
transaction. SQLite is in the initial supported set for lease-backed frontiers
when it uses a file-backed database. An in-memory database is not persistent
output.

## MySQL

Requires `features = ["mysql"]`.

```toml
kumo = { version = "0.5", features = ["mysql"] }
```

```rust
let store = MySqlStore::builder("mysql://user:pass@localhost/mydb")
    .table("items")
    .connect()
    .await?;

.store(store)
```

When `store_buffer()` is enabled, each flushed batch is inserted in one
transaction. MySQL remains available with the in-memory or pop-only frontiers,
but is rejected with lease-backed frontiers until its commit behavior is
included in the supported matrix.

## Cloud Storage

Requires `features = ["cloud"]`. For specific providers, also enable `cloud-s3`, `cloud-gcs`, or `cloud-azure`.

`CloudStore` wraps any [`object_store`](https://docs.rs/object_store) backend — S3, GCS, Azure Blob, local filesystem, or in-memory (`object_store = "^0.13.2"` in published `kumo 0.5.0`; `object_store = "^0.14.2"` on `main`). Because you construct the backend (`LocalFileSystem`, `AmazonS3Builder`, `GoogleCloudStorageBuilder`, `MicrosoftAzureBuilder`) in your own crate and pass it in as `Arc<dyn ObjectStore>`, add a matching direct `object_store` dependency to your `Cargo.toml` (`"0.13"` for published `kumo 0.5.0`, or `"0.14"` when building against `main`).

Items are buffered in memory during the crawl and written as a single object on
completion. `CloudStore` is not in the initial lease-backed pairing set.

### Supported backends

| Backend | Feature flag | `object_store` type | Credentials |
|---|---|---|---|
| Amazon S3 | `cloud-s3` | `AmazonS3Builder` | env / IAM / explicit |
| Google Cloud Storage | `cloud-gcs` | `GoogleCloudStorageBuilder` | Application Default / service account |
| Azure Blob Storage | `cloud-azure` | `MicrosoftAzureBuilder` | connection string / managed identity |
| Local filesystem | `cloud` | `LocalFileSystem` | none |
| In-memory (testing) | `cloud` | `InMemory` | none |

```toml
# Published kumo 0.5.0 uses object_store 0.13 (main uses object_store 0.14):

# base — LocalFileSystem + InMemory backends
[dependencies]
kumo = { version = "0.5", features = ["cloud"] }
object_store = "0.13"

# S3
[dependencies]
kumo = { version = "0.5", features = ["cloud-s3"] }
object_store = { version = "0.13", features = ["aws"] }

# GCS
[dependencies]
kumo = { version = "0.5", features = ["cloud-gcs"] }
object_store = { version = "0.13", features = ["gcp"] }

# Azure Blob
[dependencies]
kumo = { version = "0.5", features = ["cloud-azure"] }
object_store = { version = "0.13", features = ["azure"] }
```

### Local filesystem (dev / CI)

```rust
use std::sync::Arc;
use object_store::local::LocalFileSystem;
use kumo::store::CloudStore;

let backend = Arc::new(LocalFileSystem::new_with_prefix("/tmp/crawl")?);
let store = CloudStore::builder(backend)
    .prefix("quotes")          // object path prefix
    .build();                  // filename: items-<millis>.jsonl

.store(store)
```

### Amazon S3 (`cloud-s3`)

```rust
use std::sync::Arc;
use object_store::aws::AmazonS3Builder;
use kumo::store::CloudStore;

let s3 = Arc::new(
    AmazonS3Builder::new()
        .with_bucket_name("my-bucket")
        .with_region("us-east-1")
        .build()?,
);

let store = CloudStore::builder(s3)
    .prefix("crawls/2024")
    .build();
```

### Google Cloud Storage (`cloud-gcs`)

```rust
use std::sync::Arc;
use object_store::gcp::GoogleCloudStorageBuilder;
use kumo::store::CloudStore;

let gcs = Arc::new(
    GoogleCloudStorageBuilder::new()
        .with_bucket_name("my-bucket")
        .build()?,
);

let store = CloudStore::builder(gcs).prefix("crawls").build();
```

### Azure Blob Storage (`cloud-azure`)

```rust
use std::sync::Arc;
use object_store::azure::MicrosoftAzureBuilder;
use kumo::store::CloudStore;

let azure = Arc::new(
    MicrosoftAzureBuilder::new()
        .with_container_name("my-container")
        .with_account("my-account")
        .build()?,
);

let store = CloudStore::builder(azure).prefix("crawls").build();
```

### Output format

JSONL is the default (one JSON object per line — compatible with BigQuery, Redshift, Spark). Switch to a JSON array with `.format(CloudFormat::Json)`:

```rust
use kumo::store::{CloudStore, CloudFormat};

let store = CloudStore::builder(backend)
    .format(CloudFormat::Json)
    .filename("results.json")
    .build();
```

### Custom filename

By default the filename is `items-<unix_millis>.jsonl` (or `.json`). Override it:

```rust
CloudStore::builder(backend)
    .prefix("daily/2024-04-27")
    .filename("quotes.jsonl")
    .build();
```

## Custom Store

Implement `ItemStore` to write to any destination:

```rust
use kumo::prelude::*;
use async_trait::async_trait;

pub struct KafkaStore { /* ... */ }

#[async_trait]
impl ItemStore for KafkaStore {
    async fn store(&self, item: &serde_json::Value) -> Result<(), KumoError> {
        // publish item to Kafka topic
        Ok(())
    }
}
```

Custom stores remain compatible with the default in-memory and custom pop-only
frontiers. They are rejected when a frontier opts into durable leases because
Kumo cannot verify whether a custom store's successful `store()` or `flush()`
means the output is committed.

