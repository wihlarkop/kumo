use std::{
    collections::{HashSet, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bloomfilter::Bloom;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{
    error::KumoError,
    request::{CrawlRequest, FrontierRequest, StoredFrontierRequest},
};

use super::{DeadLetterReason, Frontier, FrontierLease, FrontierLeaseId, HealthLatch};

const DEFAULT_FLUSH_EVERY: usize = 100;
const BLOOM_CAPACITY: usize = 1_000_000;
const MAX_TEMP_CREATE_ATTEMPTS: usize = 64;

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

fn system_time_to_ms(time: SystemTime) -> Option<u64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(duration.as_millis()).ok()
}

fn system_time_from_ms(ms: u64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

fn compute_lease_expiration(now: SystemTime, ttl: Duration) -> Option<(u64, SystemTime)> {
    let expires_at = now.checked_add(ttl)?;
    let expires_at_ms = system_time_to_ms(expires_at)?;
    let normalized_expires_at = system_time_from_ms(expires_at_ms)?;
    Some((expires_at_ms, normalized_expires_at))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredFrontierLease {
    id: String,
    request: StoredFrontierRequest,
    expires_at_ms: Option<u64>,
    delivery_count: u32,
}

impl StoredFrontierLease {
    fn request(&self) -> Result<FrontierRequest, &'static str> {
        FrontierRequest::try_from(self.request.clone())
    }
}

#[derive(Debug, Clone)]
struct ActiveLease {
    id: FrontierLeaseId,
    request: FrontierRequest,
    expires_at_ms: u64,
    expires_at: SystemTime,
    delivery_count: u32,
}

impl ActiveLease {
    fn new(
        id: FrontierLeaseId,
        request: FrontierRequest,
        expires_at_ms: u64,
        expires_at: SystemTime,
        delivery_count: u32,
    ) -> Self {
        Self {
            id,
            request,
            expires_at_ms,
            expires_at,
            delivery_count,
        }
    }

    fn is_expired(&self, now: SystemTime) -> bool {
        self.expires_at <= now
    }

    fn to_frontier_lease(&self) -> FrontierLease {
        FrontierLease::new(
            self.id.clone(),
            self.request.clone(),
            Some(self.expires_at),
            self.delivery_count,
        )
    }

    fn to_stored(&self) -> StoredFrontierLease {
        StoredFrontierLease {
            id: self.id.to_string(),
            request: StoredFrontierRequest::from(&self.request),
            expires_at_ms: Some(self.expires_at_ms),
            delivery_count: self.delivery_count,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDeadLetter {
    id: String,
    request: StoredFrontierRequest,
    reason: String,
    delivery_count: u32,
    dead_lettered_at_ms: Option<u64>,
}

fn sync_parent_dir(path: &Path) -> Result<(), KumoError> {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            let dir = std::fs::File::open(parent)
                .map_err(|e| KumoError::store(format!("open {}", parent.display()), e))?;
            dir.sync_all()
                .map_err(|e| KumoError::store(format!("sync {}", parent.display()), e))?;
        }
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

fn temp_path_for(path: &Path, sequence: u64) -> PathBuf {
    let mut tmp_name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("state"));
    tmp_name.push(format!(".{}.{sequence}.tmp", std::process::id()));
    path.with_file_name(tmp_name)
}

fn create_unique_temp_file(path: &Path) -> Result<(PathBuf, std::fs::File), KumoError> {
    let mut attempt = 0;
    loop {
        let sequence = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let tmp_path = temp_path_for(path, sequence);
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err)
                if err.kind() == std::io::ErrorKind::AlreadyExists
                    && attempt + 1 < MAX_TEMP_CREATE_ATTEMPTS =>
            {
                attempt += 1;
            }
            Err(err) => {
                return Err(KumoError::store(
                    format!("open {}", tmp_path.display()),
                    err,
                ));
            }
        }
    }
}

/// Replace `path` with `contents` via a newly created same-directory temporary
/// file, `sync_all`, and a single `std::fs::rename` call.
///
/// # Failure and Durability Semantics
/// - **Pre-rename failure (`create_new`, `write_all`, or `tmp.sync_all`):**
///   `path` has not been touched, so any existing destination file remains
///   intact. Cleanup of the newly created temporary file is best-effort
///   (`let _ = std::fs::remove_file(&tmp_path)` ignores removal errors).
/// - **Rename failure (`std::fs::rename(&tmp_path, path)`):**
///   `atomic_write` never calls `remove_file(path)` before or after rename.
///   On both Unix (`rename(2)`) and Windows (`MoveFileExW` with
///   `MOVEFILE_REPLACE_EXISTING` and `FileRenameInfoEx` fallback in `std`),
///   replacement behavior and preservation of an existing destination on
///   rename failure are governed by the underlying OS and filesystem
///   (and are not guaranteed across non-POSIX, network, or cross-mount
///   filesystems). Temporary file cleanup on rename failure is likewise
///   best-effort.
/// - **Post-rename parent-directory sync (`sync_parent_dir(path)`):**
///   Runs *after* `std::fs::rename` has already succeeded. On Unix, if opening
///   or syncing the parent directory fails, `atomic_write` returns `Err` even
///   though the new file is already visible at `path`, leaving its power-loss
///   durability uncertain. On Windows and other non-Unix targets,
///   `sync_parent_dir` is currently a no-op.
///
/// Pre-existing stale `*.tmp` files are ignored on load and left untouched.
/// This helper does not guarantee unconditional atomicity across all
/// filesystems, complete power-loss durability, or crash-atomic multi-file
/// `flush_to_disk` snapshots across `queue.json`, `leases.json`,
/// `dead_letters.json`, and `seen.json`.
fn atomic_write(path: &Path, contents: &str) -> Result<(), KumoError> {
    let (tmp_path, mut tmp) = create_unique_temp_file(path)?;

    let write_and_sync = (|| -> Result<(), KumoError> {
        tmp.write_all(contents.as_bytes())
            .map_err(|e| KumoError::store(format!("write {}", tmp_path.display()), e))?;
        tmp.sync_all()
            .map_err(|e| KumoError::store(format!("sync {}", tmp_path.display()), e))?;
        Ok(())
    })();

    // Close the file handle before renaming or removing on Windows.
    drop(tmp);

    if let Err(err) = write_and_sync {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(KumoError::store(format!("rename {}", path.display()), err));
    }

    sync_parent_dir(path)
}

struct FrontierState {
    queue: VecDeque<FrontierRequest>,
    leases: Vec<ActiveLease>,
    dead_letters: Vec<StoredDeadLetter>,
    seen_bloom: Bloom<String>,
    /// Exact set of seen dedup keys — persisted so the Bloom filter can be rebuilt on resume.
    seen_exact: HashSet<String>,
    push_count: usize,
    lease_count: u64,
}

impl FrontierState {
    fn flush_to_disk(&self, dir: &Path) -> Result<(), KumoError> {
        let stored_queue: VecDeque<StoredFrontierRequest> =
            self.queue.iter().map(StoredFrontierRequest::from).collect();
        let stored_leases: Vec<StoredFrontierLease> =
            self.leases.iter().map(ActiveLease::to_stored).collect();
        let queue_json = serde_json::to_string(&stored_queue)
            .map_err(|e| KumoError::store("serialize queue", e))?;
        let leases_json = serde_json::to_string(&stored_leases)
            .map_err(|e| KumoError::store("serialize leases", e))?;
        let dead_letters_json = serde_json::to_string(&self.dead_letters)
            .map_err(|e| KumoError::store("serialize dead letters", e))?;
        let seen_json = serde_json::to_string(&self.seen_exact)
            .map_err(|e| KumoError::store("serialize seen", e))?;

        atomic_write(&dir.join("queue.json"), &queue_json)?;
        atomic_write(&dir.join("leases.json"), &leases_json)?;
        atomic_write(&dir.join("dead_letters.json"), &dead_letters_json)?;
        atomic_write(&dir.join("seen.json"), &seen_json)?;

        Ok(())
    }

    fn record_push_and_maybe_flush(
        &mut self,
        dir: &Path,
        flush_every: usize,
    ) -> Result<(), KumoError> {
        self.push_count = self.push_count.wrapping_add(1);
        if flush_every != 0 && self.push_count.is_multiple_of(flush_every) {
            self.flush_to_disk(dir)?;
        }
        Ok(())
    }

    fn reclaim_expired_leases(&mut self, now: SystemTime) {
        let mut retained = Vec::with_capacity(self.leases.len());

        for lease in self.leases.drain(..) {
            if lease.is_expired(now) {
                self.queue.push_back(lease.request);
            } else {
                retained.push(lease);
            }
        }

        self.leases = retained;
    }

    fn next_lease_id(&mut self, now: SystemTime) -> FrontierLeaseId {
        let sequence = self.lease_count;
        self.lease_count = self.lease_count.wrapping_add(1);
        let now_ms = system_time_to_ms(now).unwrap_or(0);
        FrontierLeaseId::new(format!("file-{now_ms}-{sequence}"))
    }

    fn remove_lease(&mut self, lease_id: &FrontierLeaseId) -> Option<ActiveLease> {
        let index = self.leases.iter().position(|lease| &lease.id == lease_id)?;
        Some(self.leases.remove(index))
    }
}

/// File-backed frontier that persists queue state to disk so a crawl can be
/// resumed after a crash or intentional stop.
///
/// State is stored in JSON files inside `dir`:
/// - `queue.json`        — pending URLs with depth, metadata, and retry count
/// - `leases.json`       — in-flight leased requests (requeued on open)
/// - `dead_letters.json` — terminal dead-lettered requests
/// - `seen.json`         — all dedup keys ever enqueued (used to rebuild the Bloom filter on resume)
///
/// In-memory deduplication, queue, lease, dead-letter, and flush snapshot
/// operations are serialized under a single lock so concurrent operations and
/// snapshots never observe torn in-memory state. Each individual file update
/// writes and syncs a newly created temporary file before a single
/// `std::fs::rename` call (without deleting the destination first), followed by
/// a Unix parent-directory sync (`sync_parent_dir` is currently a no-op on
/// Windows). Because `flush_to_disk` writes the four JSON files sequentially
/// and replacement/durability guarantees depend on the underlying OS and
/// filesystem, this does not provide unconditional cross-filesystem atomicity,
/// complete power-loss durability, or crash-atomic multi-file persistence.
///
/// The state is flushed every `flush_every` pushes (default: 100) and on lease
/// lifecycle transitions. Remaining unflushed state is also written when the
/// engine calls `flush()` on the frontier (end of crawl), though you should
/// call `flush()` explicitly if you stop early.
///
/// Any persistence failure during auto-flush or lease lifecycle operations is
/// latched in memory so [`Frontier::check_health`] fails without performing
/// proactive disk I/O, and [`Frontier::try_lease_request`] refuses to hand out
/// new leases while latched (retaining the recoverable in-memory state under
/// v1 partial four-file flush uncertainty). Explicit recovery requires either
/// reopening via [`FileFrontier::open`] or calling [`FileFrontier::flush`]
/// once storage recovers: `flush()` clears the latch only after a full
/// snapshot write succeeds and still reports the prior latched error once.
///
/// # Example
/// ```rust,ignore
/// // Start a new crawl (or resume if state already exists):
/// CrawlEngine::builder()
///     .frontier(FileFrontier::open("./crawl-state")?)
/// ```
pub struct FileFrontier {
    state: Mutex<FrontierState>,
    dir: PathBuf,
    flush_every: usize,
    health_latch: HealthLatch,
}

/// Snapshot of a [`FileFrontier`] in-memory state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFrontierState {
    /// Frontier directory containing `queue.json` and `seen.json`.
    pub dir: PathBuf,
    /// Number of pending requests currently in the queue.
    pub queued: usize,
    /// Number of exact seen request fingerprints loaded for deduplication.
    pub seen: usize,
    /// Number of pushes between automatic flushes. `0` means automatic flush is disabled.
    pub flush_every: usize,
}

impl std::fmt::Debug for FileFrontier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileFrontier")
            .field("dir", &self.dir)
            .field("flush_every", &self.flush_every)
            .finish()
    }
}

impl FileFrontier {
    /// Open a frontier backed by `dir`. If state files exist they are loaded
    /// automatically (resume); otherwise a fresh frontier is created.
    ///
    /// Uses an exact `HashSet` alongside the in-memory Bloom filter for
    /// enqueue deduplication — unlike [`MemoryFrontier`](crate::frontier::MemoryFrontier),
    /// deduplication checks have no Bloom false positives. Exact enqueue
    /// deduplication does not guarantee that every unique URL is visited or
    /// delivered exactly once (for example across retries, `dont_filter`
    /// requests, lease expiration/recovery, or interrupted multi-file flushes).
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, KumoError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| KumoError::store("create frontier dir", e))?;

        let queue_path = dir.join("queue.json");
        let seen_path = dir.join("seen.json");
        let leases_path = dir.join("leases.json");
        let dead_letters_path = dir.join("dead_letters.json");

        let mut bloom =
            Bloom::new_for_fp_rate(BLOOM_CAPACITY, 0.001).expect("valid bloom filter parameters");

        let seen_exact: HashSet<String> = if seen_path.exists() {
            let data = std::fs::read_to_string(&seen_path)
                .map_err(|e| KumoError::store("read seen.json", e))?;
            let urls: Vec<String> =
                serde_json::from_str(&data).map_err(|e| KumoError::store("parse seen.json", e))?;
            let mut seen = HashSet::with_capacity(urls.len());
            for url in urls {
                bloom.set(&url);
                seen.insert(url);
            }
            seen
        } else {
            HashSet::new()
        };

        let mut queue: VecDeque<FrontierRequest> = if queue_path.exists() {
            let data = std::fs::read_to_string(&queue_path)
                .map_err(|e| KumoError::store("read queue.json", e))?;
            let stored: VecDeque<StoredFrontierRequest> =
                serde_json::from_str(&data).map_err(|e| KumoError::store("parse queue.json", e))?;
            stored
                .into_iter()
                .map(FrontierRequest::try_from)
                .collect::<Result<_, _>>()
                .map_err(KumoError::store_msg)?
        } else {
            VecDeque::new()
        };

        let leases: Vec<StoredFrontierLease> = if leases_path.exists() {
            let data = std::fs::read_to_string(&leases_path)
                .map_err(|e| KumoError::store("read leases.json", e))?;
            serde_json::from_str(&data).map_err(|e| KumoError::store("parse leases.json", e))?
        } else {
            Vec::new()
        };

        for lease in leases.iter().rev() {
            queue.push_front(lease.request().map_err(KumoError::store_msg)?);
        }

        let dead_letters: Vec<StoredDeadLetter> = if dead_letters_path.exists() {
            let data = std::fs::read_to_string(&dead_letters_path)
                .map_err(|e| KumoError::store("read dead_letters.json", e))?;
            serde_json::from_str(&data)
                .map_err(|e| KumoError::store("parse dead_letters.json", e))?
        } else {
            Vec::new()
        };

        Ok(Self {
            state: Mutex::new(FrontierState {
                queue,
                leases: Vec::new(),
                dead_letters,
                seen_bloom: bloom,
                seen_exact,
                push_count: 0,
                lease_count: 0,
            }),
            dir,
            flush_every: DEFAULT_FLUSH_EVERY,
            health_latch: HealthLatch::new(),
        })
    }

    /// Override how often the state is flushed to disk (default: every 100 pushes).
    ///
    /// Set to `0` to disable automatic flushes and rely on explicit
    /// [`flush`](Self::flush) calls or the engine's final shutdown flush.
    pub fn flush_every(mut self, n: usize) -> Self {
        self.flush_every = n;
        self
    }

    /// Return a lightweight snapshot of the loaded frontier state.
    ///
    /// This is useful after opening a persisted frontier to confirm how much
    /// queued and deduplication state was recovered before resuming a crawl.
    pub async fn state(&self) -> FileFrontierState {
        let state = self.state.lock().await;
        FileFrontierState {
            dir: self.dir.clone(),
            queued: state.queue.len(),
            seen: state.seen_exact.len(),
            flush_every: self.flush_every,
        }
    }

    /// Flush current state to disk immediately. Call this before stopping the
    /// engine early if you want to resume the crawl later.
    ///
    /// If a prior auto-flush or persistence failure was latched, this writes a
    /// fresh snapshot first; only after the write succeeds does it consume the
    /// latch and return that prior error so unreported failures are never
    /// silently cleared.
    pub async fn flush(&self) -> Result<(), KumoError> {
        let state = self.state.lock().await;
        if let Err(err) = state.flush_to_disk(&self.dir) {
            self.health_latch.latch_ref(&err);
            return Err(err);
        }
        if let Some(latched) = self.health_latch.take_if_latched() {
            return Err(latched);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Frontier for FileFrontier {
    async fn push(&self, url: String, depth: usize) -> bool {
        self.push_request(CrawlRequest::get(url), depth).await
    }

    async fn push_force(&self, url: String, depth: usize, retry_count: u32) {
        self.push_request_force(FrontierRequest::new(
            CrawlRequest::get(url),
            depth,
            retry_count,
        ))
        .await;
    }

    async fn pop(&self) -> Option<(String, usize, u32)> {
        self.pop_request().await.map(|queued| {
            (
                queued.request().url().to_string(),
                queued.depth(),
                queued.retry_count(),
            )
        })
    }

    async fn push_request(&self, request: CrawlRequest, depth: usize) -> bool {
        let mut state = self.state.lock().await;
        if !request.dont_filter_enabled() {
            let url = request.dedup_key().to_string();
            if !state.seen_bloom.check(&url) {
                state.seen_bloom.set(&url);
            }
            if !state.seen_exact.insert(url) {
                return false;
            }
        }

        state
            .queue
            .push_back(FrontierRequest::new(request, depth, 0));
        if let Err(err) = state.record_push_and_maybe_flush(&self.dir, self.flush_every) {
            self.health_latch.latch_owned(err);
        }
        true
    }

    async fn push_request_force(&self, queued: FrontierRequest) {
        let mut state = self.state.lock().await;
        state.queue.push_back(queued);
        if let Err(err) = state.record_push_and_maybe_flush(&self.dir, self.flush_every) {
            self.health_latch.latch_owned(err);
        }
    }

    async fn pop_request(&self) -> Option<FrontierRequest> {
        let mut state = self.state.lock().await;
        state.reclaim_expired_leases(SystemTime::now());
        state.queue.pop_front()
    }

    async fn lease_request(&self, ttl: Duration) -> Option<FrontierLease> {
        self.try_lease_request(ttl).await.ok().flatten()
    }

    async fn try_lease_request(&self, ttl: Duration) -> Result<Option<FrontierLease>, KumoError> {
        let mut state = self.state.lock().await;
        self.health_latch.check()?;
        let now = SystemTime::now();
        state.reclaim_expired_leases(now);

        let Some((expires_at_ms, expires_at)) = compute_lease_expiration(now, ttl) else {
            tracing::warn!(
                target: crate::logging::target::CRAWL,
                event = "frontier.file.lease_ttl_invalid",
                dir = %self.dir.display(),
                ttl_secs = ttl.as_secs(),
                ttl_subsec_nanos = ttl.subsec_nanos(),
                "cannot lease request: lease expiration cannot be represented as a finite millisecond timestamp"
            );
            return Ok(None);
        };

        let Some(request) = state.queue.pop_front() else {
            return Ok(None);
        };
        let id = state.next_lease_id(now);
        let active = ActiveLease::new(id, request, expires_at_ms, expires_at, 1);
        let lease = active.to_frontier_lease();

        // Retain the in-memory lease before flushing; under v1 sequential
        // four-file writes a partial flush leaves unknown disk state, so we
        // withhold the lease from the caller and latch the error instead of
        // claiming pre-commit disk rollback.
        state.leases.push(active);
        if let Err(err) = state.flush_to_disk(&self.dir) {
            self.health_latch.latch_ref(&err);
            return Err(err);
        }

        Ok(Some(lease))
    }

    async fn check_health(&self) -> Result<(), KumoError> {
        self.health_latch.check()
    }

    async fn ack_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let mut state = self.state.lock().await;
        state.remove_lease(lease_id);
        if let Err(err) = state.flush_to_disk(&self.dir) {
            self.health_latch.latch_ref(&err);
            return Err(err);
        }
        Ok(())
    }

    async fn release_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let mut state = self.state.lock().await;
        if let Some(lease) = state.remove_lease(lease_id) {
            state.queue.push_back(lease.request);
        }
        if let Err(err) = state.flush_to_disk(&self.dir) {
            self.health_latch.latch_ref(&err);
            return Err(err);
        }
        Ok(())
    }

    async fn dead_letter(
        &self,
        lease_id: &FrontierLeaseId,
        reason: DeadLetterReason,
    ) -> Result<(), KumoError> {
        let mut state = self.state.lock().await;
        if let Some(lease) = state.remove_lease(lease_id) {
            state.dead_letters.push(StoredDeadLetter {
                id: lease.id.to_string(),
                request: StoredFrontierRequest::from(&lease.request),
                reason: reason.as_str().to_string(),
                delivery_count: lease.delivery_count,
                dead_lettered_at_ms: system_time_to_ms(SystemTime::now()),
            });
        }
        if let Err(err) = state.flush_to_disk(&self.dir) {
            self.health_latch.latch_ref(&err);
            return Err(err);
        }
        Ok(())
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn len(&self) -> usize {
        let mut state = self.state.lock().await;
        state.reclaim_expired_leases(SystemTime::now());
        state.queue.len()
    }

    async fn flush(&self) -> Result<(), KumoError> {
        FileFrontier::flush(self).await
    }
}
