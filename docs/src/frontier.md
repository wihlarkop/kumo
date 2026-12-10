# Frontiers and Scheduling

The frontier stores pending crawl requests and deduplication state. The
scheduler decides when those requests are eligible to run.

This split matters in production crawls:

- `Frontier` stores pending requests.
- `CrawlScheduler` applies priority, fingerprint-based deduplication, retry
  timing, and politeness rules.
- `CrawlEngine` drives workers and flushes the frontier before shutdown.

The default setup works without configuration.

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
kumo = { version = "0.5", features = ["persistence"] }
```

```rust
use kumo::FileFrontier;

CrawlEngine::builder()
    .frontier(FileFrontier::open("frontier")?)
    .run(MySpider)
    .await?;
```

Published `kumo 0.5.0` stores pending requests and deduplication state in
`queue.json` and `seen.json`. Earlier unreleased `main` also stored in-flight
leases in `leases.json` and dead letters in `dead_letters.json`. The Format v2
layout and migration API below apply to unreleased `main`.

### Format v2 on unreleased main

`FileFrontier::open` takes a cooperative exclusive OS lock on `frontier.lock` for
the lifetime of the instance. Drop the frontier before reopening the same
directory. Keep the lock file and directory in place while an instance is
running. Older Kumo versions ignore the lock and must stay off the v2 directory.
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

### Failures and durability

| Failure point | Effect |
|---------------|--------|
| Before manifest replacement | The previous generation stays authoritative. The operation restores any queue, deduplication, lease, or counter changes it made and records the error. Earlier buffered pushes stay in memory. |
| After manifest replacement, during directory sync | The new generation is visible and in-memory state follows it. The operation records the sync error, skips cleanup, and withholds any newly created lease. |

`check_health()` reports a recorded error without clearing it. An explicit
`flush()` that successfully commits the current state returns and clears the prior
recorded error. Stop and inspect persistence errors before resuming work,
especially when the manifest replacement already took effect.

On supported local filesystems the manifest switch separates process-crash
recovery from incomplete writes. On Unix, directory sync before and after the
switch provides the usual power-loss barriers on filesystems and hardware that
honor them. The frontier directory and its ancestors must also have durable
directory entries. Windows syncs file contents but has no directory-entry sync
in this implementation. Keeping two snapshots does not guarantee power-loss
recovery on Windows.

### Offline migration and recovery on unreleased main

1. Stop all old Kumo processes that use the legacy directory. Make a separate
   offline copy of the required files in an operator-owned backup directory.
2. Use distinct, non-overlapping paths for the source, backup, and destination.
   Use direct paths without symlinks, junctions, or filesystem aliases. On Windows,
   use local drive paths. The destination must be absent and its parent must
   exist. Keep all three paths offline for the duration of migration.
3. Call `FileFrontier::migrate_legacy(source, destination, verified_backup)`
   from a program built against unreleased `main`. Migration checks that the
   source and backup both contain the complete two-file or four-file layout
   with byte-for-byte identical legacy files. It parses those verified bytes
   and commits them to the new destination, with legacy in-flight requests
   moved to the front of the queue. Source and backup are read-only.
4. Open the destination only after migration returns success. If migration
   errors or is interrupted, leave the attempted destination offline for
   inspection. Keep the original and backup, and choose a new unused destination
   for any retry. An interruption immediately after directory creation can
   leave an empty directory before the migration marker is written. A directory
   that opens successfully is insufficient evidence that migration completed.

Matching the backup only verifies the copied bytes. It cannot establish
historical consistency or power-loss durability, or repair an already torn
legacy write. Older versions cannot read v2. To roll back before any v2
progress, stop the v2 process and run the old version against the original
legacy directory or a verified restored copy. Later v2 progress does not
carry back to the legacy files.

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
kumo = { version = "0.5", features = ["redis-frontier"] }
```

```rust
use kumo::RedisFrontier;

let frontier = RedisFrontier::new(
    "redis://127.0.0.1:6379",
    "my-crawl:queue",
    "my-crawl:seen",
).await?;

CrawlEngine::builder()
    .frontier(frontier)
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

