# Frontiers and Scheduling

The frontier stores pending crawl requests and deduplication state. The
scheduler decides when those requests are eligible to run.

This split matters in production crawls:

- `Frontier` stores pending requests.
- `CrawlScheduler` applies priority, fingerprint-based deduplication, retry
  timing, and politeness rules.
- `CrawlEngine` drives workers and flushes the frontier before shutdown.

The default setup works without configuration.

On unreleased `main`, a lease-backed `FileFrontier` or `RedisFrontier` also
needs a supported output store. A persistent request frontier alone does not
persist scraped items. See [Lease-backed output pairings](stores.md#lease-backed-output-pairings-unreleased-on-main)
before selecting one.

## MemoryFrontier (default)

The default frontier is held in RAM and is lost when the process exits.
It supports `CrawlRequest` priority scheduling: higher priority requests are
fetched first, and requests with equal priority keep FIFO order. Its heap-backed
queue keeps insertion and removal at `O(log n)`, so large pending queues do not
degrade into repeated linear scans.

```rust
CrawlEngine::builder()
    // no .frontier() call: uses MemoryFrontier automatically
    .run(MySpider)
    .await?;
```

## FileFrontier

Requires `features = ["persistence"]`. Persists the request queue to disk and is
flushed by the engine before shutdown. It preserves request method, headers,
body, priority, metadata, retry count, delayed retry timing, and dedup state.

```toml
kumo = { version = "0.5", features = ["persistence", "sqlite"] }
```

```rust
use kumo::{store::SqliteStore, FileFrontier};

let store = SqliteStore::builder("sqlite://crawl-items.db?mode=rwc")
    .table("items")
    .connect()
    .await?;

CrawlEngine::builder()
    .frontier(FileFrontier::open("frontier")?)
    .store(store)
    .run(MySpider)
    .await?;
```

The example uses a file-backed SQLite database for output that should persist
across restarts. Startup validation recognizes the concrete `SqliteStore`
type; it cannot make an in-memory database persistent. On unreleased `main`,
lease-backed crawls reject the default `StdoutStore`, file stores, cloud stores,
MySQL, custom stores, and custom lease-enabled frontiers before engine startup.
The accepted output pairings and their durability limits are described in
[Stores](stores.md#lease-backed-output-pairings-unreleased-on-main).

Published `kumo 0.5.0` stores pending requests and deduplication state in
`queue.json` and `seen.json`. Earlier unreleased `main` also stored in-flight
leases in `leases.json` and dead letters in `dead_letters.json`. The Format v2
layout and migration API below apply to unreleased `main`.

### Format v2 on unreleased main

`FileFrontier::open` takes a cooperative exclusive OS lock on `frontier.lock` for
the lifetime of the instance and its outstanding persistence transactions.
Reopen the same directory after the instance and all outstanding transactions
release the lock. Keep the lock file and directory in place during that time.
Older Kumo versions ignore the lock and must stay off the v2 directory.
A fresh open creates the lock file. The first flush or lease transition creates
the first committed snapshot.

| File | Contents |
|------|----------|
| `frontier.lock` | Cooperative ownership lock |
| `manifest.json` | Format version, active generation, previous committed generation, snapshot filename, exact byte length, and CRC32 |
| `snapshot-{generation:020}.json` | Pending requests, in-flight leases, dead letters, lease sequence, and exact deduplication keys |

On flush, Kumo writes and syncs a staging file, publishes an immutable snapshot
under a new generation number, then writes and syncs a staged manifest. The
manifest replacement makes the commit visible. On open, Kumo checks the
manifest, the canonical snapshot name, the exact byte length, and the IEEE CRC32
before loading requests. CRC32 detects accidental corruption. It offers no
tamper protection. Opening requeues any committed in-flight leases before
returning, so those requests may run again. Work that was queued only in memory
can be lost when the process stops unexpectedly.

Kumo retains the current and immediately preceding committed generation for
diagnostics. The manifest alone selects the active snapshot. If the committed
state is incomplete, mixed, or corrupt, open fails and leaves generation
selection to the operator. Cleanup touches only files with exact Kumo-owned
names. Unrelated files and old generic `.tmp` files are left alone. Budget
space for two retained snapshots plus a full new snapshot and manifest staging
files during a flush. Interrupted commits and failed cleanup can leave extra
files on disk.

### Async persistence and cancellation

Async calls that persist state require an active Tokio runtime. This includes
explicit flushes, pushes that reach the automatic flush threshold, leases
that select a request, and lease settlement calls. Settling an absent lease ID
still commits the current snapshot. Without a Tokio runtime, a call that
requires persistence records a store error before changing state.
`check_health()` reports errors from entry points whose signatures return a
boolean, an option, or no value. RAM-only paths, such as below-threshold pushes,
duplicate pushes, empty lease polls, and state inspection, can run without
Tokio. `FileFrontier::open` and offline `FileFrontier::migrate_legacy` are
synchronous, including any recovery writes they perform.

Each instance admits one persistence transaction at a time. Calls wait
asynchronously for the state guard before submitting work to Tokio's blocking
pool. The blocking transaction owns the guard and directory lock through
mutation, snapshot construction, filesystem sync and publication, rollback or
finalization, and health updates. RAM-only operations share the same state
guard. A stalled write or a saturated blocking pool can delay other operations
on that instance.

Canceling a call before submission leaves the persistence operation untouched.
Once submitted, it can commit even if the caller never receives the result.
A lost reply can hide a committed enqueue, flush, or lease settlement. Retrying
an ambiguous enqueue can add another request. A committed lease whose reply was
lost is eligible for reclamation through later expiry processing or reopen.

Runtime shutdown can discard a queued transaction before mutation and record
a store error. A started transaction can outlive its caller. A runtime
shutdown timeout stops waiting while the worker can still be running. The worker keeps the directory
locked while it can write. Dropping a frontier performs no implicit flush or
synchronous join. Await the engine's cooperative shutdown path for its final
flush. A hard abort can skip scheduler cleanup and the final flush.

### Failures and durability

| Failure point | Effect |
|---------------|--------|
| Before manifest replacement | The previous generation stays authoritative. The operation restores any queue, deduplication, lease, or counter changes it made and records the error. Earlier buffered pushes stay in memory. |
| After manifest replacement, during directory sync | The new generation is visible and in-memory state follows it. The operation records the sync error, skips cleanup, and withholds any newly created lease. |

`check_health()` reports a recorded error without clearing it or accessing disk.
An explicit `flush()` that successfully commits the current state returns and
clears the prior recorded error when its caller observes completion. If the caller drops the
future before observing completion, the prior error stays latched. A completed
flush with a prior error retains the state guard and directory lock while its
future remains live and unpolled. Other operations that need the guard wait
until the future is polled to completion or dropped.

A persistence panic after work begins marks the instance terminal before
releasing the state guard. A panic during submission also fails the instance
closed. Health reports the terminal error, mutations and flushes are rejected,
and `state()` returns the counts from before the failed operation.
Drop the instance and reopen the directory after its lock is released to
recover from the authoritative manifest. Stop and inspect persistence errors
before resuming work, especially when the manifest replacement already took
effect.

On supported local filesystems the manifest switch separates process-crash
recovery from incomplete writes. On Unix, directory sync before and after the
switch provides the usual power-loss barriers on filesystems and hardware that
honor them. The frontier directory and its ancestors must also have durable
directory entries. Windows syncs file contents but has no directory-entry sync
in this implementation. Keeping two snapshots does not guarantee power-loss
recovery on Windows.

### Offline migration and recovery on unreleased main

1. Stop all old Kumo processes that use the legacy directory. Make an independent
   offline copy of the required files in an operator-owned backup directory.
2. Use distinct, non-overlapping paths for the source, backup, and destination.
   Use direct paths without symlinks, junctions, or filesystem aliases. Keep all
   three paths and the new reservation offline and in place during migration.
   The destination must be absent and its parent must exist. Use 1 to 64 ASCII
   letters, digits, hyphens, or underscores for the destination name and avoid
   Windows device names.
3. Call `FileFrontier::migrate_legacy(source, destination, verified_backup)`
   from a program built against unreleased `main`. Kumo checks that both inputs
   have the same supported legacy layout and byte-for-byte identical files.
   On Unix it compares device and inode from the opened file handles and
   rejects any file shared across the inputs, including hardlinks. On Windows
   use direct canonical local drive paths and verify that the backup is an
   independent copy. Kumo checks layout and bytes on Windows. Physical
   independence, including the absence of hardlinks, is the operator's check.
4. After validating the verified source bytes, Kumo exclusively creates and syncs `.kumo-migration-<destination-name>` in
   the destination's canonical parent. It syncs that parent on Unix before
   creating the destination directory. It preserves both inputs and commits a
   new snapshot with legacy in-flight requests moved to the front of the queue.

Reads of legacy and v2 records reject unknown and duplicate structural fields
in requests and headers. Omitted or null optional values and application
metadata retain their existing meaning.

The manifest replacement makes the migration visible. A successful return
also requires the applicable directory syncs. While the sibling reservation
exists, `FileFrontier::open` rejects a missing destination, a malformed or
unreadable reservation, and a destination without a matching in-directory
marker and a valid committed snapshot. The marker alone does not establish
migration success. On Windows the file contents are synced. Directory entries
still have no power-loss barrier. The reservation assumes cooperative,
offline access to the paths during migration.

Kumo retains the sibling marker after success. There is no automatic marker
removal or finalization step. After confirmed success, the operator may leave
the marker in place or remove it with the destination offline. A successfully
migrated directory can move as a complete unit to an unreserved path while
offline. The old marker continues to reserve the old path until the operator
removes it. Leave interrupted destinations and markers together at their
original paths. Kumo leaves failed artifacts in place. Keep both legacy inputs
and choose a different unused path for any retry. If migration was interrupted
after the manifest became visible, opening the state does not establish that
the migration call completed or that its final sync succeeded.

Matching a backup establishes byte equality. It cannot establish historical
consistency or power-loss durability, or repair an already torn legacy write.
Older versions cannot read v2. To roll back before any v2 progress, stop the v2
process and run the old version against the original legacy directory or a
verified restored copy. Later v2 progress does not carry back to the legacy
files.

Use `FileFrontier::state().await` after opening a frontier to inspect recovered
queue and deduplication counts:

```rust
let frontier = FileFrontier::open("frontier")?;
let state = frontier.state().await;
println!(
    "recovered {} queued requests and {} seen fingerprints",
    state.queued, state.seen
);
```

Automatic flushing happens every 100 pushes by default. Use
`.flush_every(n)` to tune that interval. Use `.flush_every(0)` to disable
push-triggered flushes. Explicit flushes, shutdown flushes, and lease-transition
commits still persist state.

## RedisFrontier

Requires `features = ["redis-frontier"]`. Distributes the request queue across
multiple processes via Redis.

```toml
kumo = { version = "0.5", features = ["redis-frontier", "postgres"] }
```

```rust
use kumo::{RedisFrontier, store::PostgresStore};

let store = PostgresStore::builder("postgres://user:pass@localhost/mydb")
    .table("items")
    .connect()
    .await?;

let frontier = RedisFrontier::new(
    "redis://127.0.0.1:6379",
    "my-crawl:queue",
    "my-crawl:seen",
).await?;

CrawlEngine::builder()
    .frontier(frontier)
    .store(store)
    .run(MySpider)
    .await?;
```

Multiple processes can use the same Redis queue and seen keys. They share the
queue and deduplication set.

On `main` (unreleased; not yet in published `kumo 0.5.0`), `RedisFrontier` also stores delayed requests, in-progress leases, lease
deadlines, delivery counts, and dead letters in Redis keys derived from the
queue key. Delayed retry requests are kept in a Redis sorted set until their
scheduled time, so workers do not repeatedly pop and requeue future work.
Leased requests are tracked with a deadline; expired leases are reclaimed back
to the pending queue, `ack_lease(id)` removes completed work, `release_lease(id)`
returns in-flight work to the queue, and `dead_letter(id, reason)` records a
terminal failure for audit.

Ready Redis requests are stored in a derived priority sorted set. Higher
`CrawlRequest::priority(...)` values are delivered first; requests with the same
priority keep FIFO order. Older Redis frontiers that still have pending entries
in the original list key are migrated into the priority set in small batches
when workers poll the frontier.

## PolitenessPolicy

Use `PolitenessPolicy` to limit pressure on each domain:

```rust
use std::time::Duration;
use kumo::prelude::*;

CrawlEngine::builder()
    .concurrency(32)
    .politeness(
        PolitenessPolicy::new()
            .per_domain_concurrency(2)
            .per_domain_delay(Duration::from_millis(500)),
    )
    .run(MySpider)
    .await?;
```

`.crawl_delay(duration)` is still available as shorthand for setting the default
per-domain scheduler delay.

Add `.jitter(duration)` when many requests may become eligible at the same time.
Kumo adds a random extra delay from zero up to the configured jitter after each
completed request for that domain.

When robots.txt contains `Crawl-delay`, Kumo uses the larger of the configured
per-domain delay and the robots delay. Disable this with
`.respect_robots_crawl_delay(false)` if your application handles robots timing
outside Kumo.

## FingerprintPolicy

The scheduler deduplicates requests by fingerprint. The default fingerprint
normalizes host casing, removes URL fragments, and sorts query parameters.

```rust
CrawlEngine::builder()
    .fingerprint_policy(
        FingerprintPolicy::default().strip_tracking_params(true),
    )
    .run(MySpider)
    .await?;
```

Tracking-parameter stripping removes `utm_*`, `fbclid`, and `gclid`.

`CrawlRequest::dont_filter(true)` bypasses request deduplication for an
individual request. This is useful for deliberate revisits such as retrying a
page after a state change or fetching the same endpoint with a different
request body.

## Lease API Foundation _(unreleased on `main`)_

On `main` (unreleased; not yet in published `kumo 0.5.0`), `Frontier` includes a lease/dead-letter API for durable frontier
implementations:

- `lease_request(ttl)` leases the next request for in-flight processing.
- `ack_lease(id)` marks a leased request as complete.
- `release_lease(id)` returns a leased request to the frontier.
- `dead_letter(id, reason)` records a terminal request for audit or replay.

The default implementation is compatibility-first: it wraps `pop_request()` in
an ephemeral `FrontierLease` and treats ack, release, and dead-letter calls as
no-ops. That means existing custom frontiers keep compiling and keep their
current pop-only behavior until they explicitly override the lease methods.

On unreleased main, `FileFrontier` commits in-flight requests in its Format v2
snapshot. `ack_lease(id)` removes the lease, `release_lease(id)` returns the
request to the pending queue, and `dead_letter(id, reason)` stores it with the
dead-letter records.
`RedisFrontier` overrides the same lease methods with Redis-backed
in-progress, delayed, and dead-letter state for distributed crawls.

`CrawlScheduler` uses leases only when a frontier reports durable lease support.
The engine acks successfully completed or skipped leased requests after their
lifecycle is terminal, releases aborting hook/error paths for recovery, and
dead-letters leased task panics and retry-exhausted requests to avoid losing
terminal failures that should be audited or replayed deliberately.

Managed HTTP stops network work five seconds ahead of a known lease expiry
to leave time for local settlement. This margin provides no storage-latency
or exclusive-ownership guarantee. When recovery is needed before expiry, the
coordinator releases the original lease once. An already expired lease is
left to backend reclaim. Pop-only frontiers return the original request to
their queue. A failed or unconfirmed durable settlement is never replayed by
admission cleanup.

Robots 429 and short lease-headroom deferrals use a bounded, process-local
due-time map. A retry after a deferral restarts the original request and may
repeat earlier hops. Due times disappear on restart and are independent
across workers. Crawler-side delays therefore do not coordinate a shared
Redis frontier across processes. These changes preserve the existing
store/frontier commit boundary and delivery limitations.

## Tuning the Bloom Filter

`MemoryFrontier` uses a Bloom filter for deduplication. The default is sized for
1 million unique request fingerprints. For small crawls, reduce it to save
memory; for very large crawls, increase it to reduce false-positive skips:

```rust
CrawlEngine::builder()
    .max_urls(100_000)   // right-size for your crawl
    .run(MySpider)
    .await?;
```

Setting `max_urls` too low increases the false-positive rate, meaning some new
request fingerprints may be skipped as duplicates. Setting it too high wastes
memory. Rule of thumb: set it to twice your expected unique request count.

