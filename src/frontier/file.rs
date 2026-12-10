use std::{
    collections::{HashSet, VecDeque},
    fmt, fs,
    io::{Read, Write},
    marker::PhantomData,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bloomfilter::Bloom;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor, value::MapAccessDeserializer},
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, OwnedMutexGuard},
    task::{JoinError, JoinHandle},
};

use crate::{
    error::KumoError,
    request::{CrawlRequest, FrontierRequest, StoredFrontierRequest},
};

use super::{DeadLetterReason, Frontier, FrontierLease, FrontierLeaseId, HealthLatch};

const DEFAULT_FLUSH_EVERY: usize = 100;
const BLOOM_CAPACITY: usize = 1_000_000;
const MAX_TEMP_CREATE_ATTEMPTS: usize = 64;

const FORMAT_VERSION: u32 = 2;
const LOCK_FILE_NAME: &str = "frontier.lock";
const MANIFEST_FILE_NAME: &str = "manifest.json";
const MIGRATION_RESERVATION_PREFIX: &str = ".kumo-migration-";
const MIGRATION_MARKER_VERSION: &str = "kumo-file-frontier-migration-v1";
const MAX_MIGRATION_NAME_LEN: usize = 64;
const SNAPSHOT_PREFIX: &str = "snapshot-";
const SNAPSHOT_SUFFIX: &str = ".json";
const SNAPSHOT_GEN_DIGITS: usize = 20;
const CANONICAL_SNAPSHOT_NAME_LEN: usize =
    SNAPSHOT_PREFIX.len() + SNAPSHOT_GEN_DIGITS + SNAPSHOT_SUFFIX.len();
const KUMO_TEMP_INFIX: &str = ".kumo.";
const TEMP_SUFFIX: &str = ".tmp";

const LEGACY_QUEUE_FILE: &str = "queue.json";
const LEGACY_SEEN_FILE: &str = "seen.json";
const LEGACY_LEASES_FILE: &str = "leases.json";
const LEGACY_DEAD_LETTERS_FILE: &str = "dead_letters.json";
const LEGACY_FILES: [&str; 4] = [
    LEGACY_QUEUE_FILE,
    LEGACY_SEEN_FILE,
    LEGACY_LEASES_FILE,
    LEGACY_DEAD_LETTERS_FILE,
];

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

/// IEEE 802.3 CRC-32 lookup table for non-security snapshot integrity checks.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute IEEE CRC-32 over `bytes`.
///
/// This detects accidental truncation, torn writes, and storage bit-rot. It is
/// not a cryptographic MAC or signature and provides no tamper resistance
/// against an adversary with write access to the frontier directory.
fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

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

fn canonical_snapshot_filename(generation: u64) -> String {
    format!("{SNAPSHOT_PREFIX}{generation:020}{SNAPSHOT_SUFFIX}")
}

enum ParsedSnapshotGen {
    Valid(u64),
    Invalid,
}

fn parse_20_digit_generation(digits: &str) -> Option<ParsedSnapshotGen> {
    if digits.len() != SNAPSHOT_GEN_DIGITS || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match digits.parse::<u64>() {
        Ok(generation) if generation >= 1 => Some(ParsedSnapshotGen::Valid(generation)),
        _ => Some(ParsedSnapshotGen::Invalid),
    }
}

fn is_valid_pid_seq_suffix(suffix: &str) -> bool {
    let Some((pid, seq)) = suffix.split_once('.') else {
        return false;
    };
    !pid.is_empty()
        && !seq.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && seq.bytes().all(|b| b.is_ascii_digit())
        && pid
            .parse::<u32>()
            .is_ok_and(|value| value.to_string() == pid)
        && seq
            .parse::<u64>()
            .is_ok_and(|value| value.to_string() == seq)
}

fn parse_canonical_snapshot_filename(name: &str) -> Option<ParsedSnapshotGen> {
    if name.len() != CANONICAL_SNAPSHOT_NAME_LEN {
        return None;
    }
    let digits = name
        .strip_prefix(SNAPSHOT_PREFIX)?
        .strip_suffix(SNAPSHOT_SUFFIX)?;
    parse_20_digit_generation(digits)
}

fn parse_snapshot_temp_filename(name: &str) -> Option<ParsedSnapshotGen> {
    let without_tmp = name.strip_suffix(TEMP_SUFFIX)?;
    let (base, pid_seq) = without_tmp.split_once(KUMO_TEMP_INFIX)?;
    if !is_valid_pid_seq_suffix(pid_seq) {
        return None;
    }
    parse_canonical_snapshot_filename(base)
}

fn is_manifest_temp_filename(name: &str) -> bool {
    let Some(without_tmp) = name.strip_suffix(TEMP_SUFFIX) else {
        return false;
    };
    let Some((base, pid_seq)) = without_tmp.split_once(KUMO_TEMP_INFIX) else {
        return false;
    };
    base == MANIFEST_FILE_NAME && is_valid_pid_seq_suffix(pid_seq)
}

fn is_legacy_v1_filename(name: &str) -> bool {
    LEGACY_FILES.contains(&name)
}

fn is_legacy_v1_temp_filename(name: &str) -> bool {
    let Some(without_tmp) = name.strip_suffix(TEMP_SUFFIX) else {
        return false;
    };
    for legacy in LEGACY_FILES {
        if without_tmp == legacy {
            return true;
        }
        if let Some(suffix) = without_tmp
            .strip_prefix(legacy)
            .and_then(|s| s.strip_prefix('.'))
            && is_valid_pid_seq_suffix(suffix)
        {
            return true;
        }
    }
    false
}

fn is_frontier_artifact(name: &str) -> bool {
    name == LOCK_FILE_NAME
        || name == MANIFEST_FILE_NAME
        || name == "legacy-v1-backup"
        || parse_canonical_snapshot_filename(name).is_some()
        || parse_snapshot_temp_filename(name).is_some()
        || is_manifest_temp_filename(name)
        || is_legacy_v1_filename(name)
}

fn artifact_alias(name: &str) -> Option<String> {
    // Case and trailing-dot/space variants can resolve to reserved paths on
    // Windows. Never sweep an alias or mistake a directory with one for fresh.
    #[cfg(windows)]
    {
        let canonical = name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        if canonical != name && is_frontier_artifact(&canonical) {
            return Some(name.to_owned());
        }
    }
    let _ = name;
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestSnapshotRef {
    file: String,
    bytes: u64,
    crc32: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FormatV2Manifest {
    format_version: u32,
    generation: u64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    previous_generation: Option<u64>,
    snapshot: ManifestSnapshotRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FormatV2Snapshot {
    format_version: u32,
    generation: u64,
    lease_count: u64,
    queue: Vec<StoredFrontierRequest>,
    leases: Vec<StoredFrontierLease>,
    dead_letters: Vec<StoredDeadLetter>,
    seen: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredFrontierLease {
    id: String,
    request: StoredFrontierRequest,
    expires_at_ms: Option<u64>,
    delivery_count: u32,
}

// Read the original JSON with a FileFrontier-local structural schema before
// the shared types can ignore unknown keys. Map-only visitors also reject
// positional arrays, and the derived field decoder rejects duplicate keys.
struct ObjectShape<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectShape<T> {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object")
    }

    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self, M::Error> {
        T::deserialize(MapAccessDeserializer::new(map))?;
        Ok(self)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectShape<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(Self(PhantomData))
    }
}

// These read-only projections check field names and nesting. The shared
// decoder still validates values and supplies the stored request data.
#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontierRequestShape {
    request: ObjectShape<CrawlRequestShape>,
    depth: IgnoredAny,
    retry_count: IgnoredAny,
    scheduled_at_ms: Option<IgnoredAny>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CrawlRequestShape {
    url: IgnoredAny,
    method: IgnoredAny,
    headers: Vec<ObjectShape<HeaderShape>>,
    body: Option<IgnoredAny>,
    priority: IgnoredAny,
    meta: IgnoredAny,
    dont_filter: IgnoredAny,
    dedup_key: Option<IgnoredAny>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderShape {
    name: IgnoredAny,
    value: IgnoredAny,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct LeaseOrDeadLetterShape {
    request: ObjectShape<FrontierRequestShape>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct SnapshotRequestsShape {
    queue: Vec<ObjectShape<FrontierRequestShape>>,
    leases: Vec<ObjectShape<LeaseOrDeadLetterShape>>,
    dead_letters: Vec<ObjectShape<LeaseOrDeadLetterShape>>,
}

fn decode_with_request_shape<T: DeserializeOwned, Shape: DeserializeOwned>(
    bytes: &[u8],
    context: impl Into<String>,
) -> Result<T, KumoError> {
    let context = context.into();
    serde_json::from_slice::<Shape>(bytes).map_err(|e| KumoError::store(context.clone(), e))?;
    serde_json::from_slice(bytes).map_err(|e| KumoError::store(context, e))
}

fn load_request(stored: StoredFrontierRequest) -> Result<FrontierRequest, KumoError> {
    // The shared decoder uses SystemTime addition. Check the persisted delay
    // first so an out-of-range timestamp returns a store error on every platform.
    let fields = serde_json::to_value(&stored)
        .map_err(|e| KumoError::store("inspect stored request timestamp", e))?;
    if let Some(ms) = fields["scheduled_at_ms"].as_u64()
        && system_time_from_ms(ms).is_none()
    {
        return Err(KumoError::store_msg(
            "invalid stored request schedule timestamp",
        ));
    }
    // CrawlRequest stores one value per header name. Both legacy writers
    // emitted that representation, so reject records the decoder would
    // otherwise silently collapse.
    if let Some(headers) = fields["request"]["headers"].as_array() {
        let mut names = HashSet::with_capacity(headers.len());
        for header in headers {
            if let Some(name) = header["name"].as_str()
                && !names.insert(name.to_ascii_lowercase())
            {
                return Err(KumoError::store_msg("duplicate stored request header name"));
            }
        }
    }
    FrontierRequest::try_from(stored).map_err(KumoError::store_msg)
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

struct ReclaimedLeaseMeta {
    original_index: usize,
    id: FrontierLeaseId,
    expires_at_ms: u64,
    expires_at: SystemTime,
    delivery_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDeadLetter {
    id: String,
    request: StoredFrontierRequest,
    reason: String,
    delivery_count: u32,
    dead_lettered_at_ms: Option<u64>,
}

fn validate_stored_leases(stored_leases: &[StoredFrontierLease]) -> Result<(), KumoError> {
    let mut seen_ids = HashSet::with_capacity(stored_leases.len());
    for lease in stored_leases {
        if lease.id.is_empty() || lease.delivery_count == 0 {
            return Err(KumoError::store_msg(
                "invalid persisted lease identity or delivery count",
            ));
        }
        if !seen_ids.insert(lease.id.as_str()) {
            return Err(KumoError::store_msg("duplicate lease id in frontier state"));
        }
        if lease.expires_at_ms.and_then(system_time_from_ms).is_none() {
            return Err(KumoError::store_msg(
                "invalid persisted lease expiration timestamp",
            ));
        }
    }
    Ok(())
}

fn validate_stored_dead_letters(dead_letters: &[StoredDeadLetter]) -> Result<(), KumoError> {
    for dead_letter in dead_letters {
        if dead_letter.id.is_empty() || dead_letter.delivery_count == 0 {
            return Err(KumoError::store_msg(
                "invalid persisted dead-letter identity or delivery count",
            ));
        }
        if let Some(ms) = dead_letter.dead_lettered_at_ms
            && system_time_from_ms(ms).is_none()
        {
            return Err(KumoError::store_msg(
                "invalid persisted dead-letter timestamp",
            ));
        }
        load_request(dead_letter.request.clone())?;
    }
    Ok(())
}
fn sync_parent_dir(path: &Path) -> Result<(), KumoError> {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            let dir = fs::File::open(parent)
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

fn kumo_temp_path_for(path: &Path, sequence: u64) -> PathBuf {
    let mut tmp_name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("state"));
    tmp_name.push(format!(
        "{KUMO_TEMP_INFIX}{}.{sequence}{TEMP_SUFFIX}",
        std::process::id()
    ));
    path.with_file_name(tmp_name)
}

fn create_unique_temp_file(path: &Path) -> Result<(PathBuf, fs::File), KumoError> {
    let mut attempt = 0;
    loop {
        let sequence = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let tmp_path = kumo_temp_path_for(path, sequence);
        match fs::OpenOptions::new()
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

#[derive(Clone, Copy)]
enum FailedCommitArtifacts {
    Remove,
    Preserve,
}

impl FailedCommitArtifacts {
    fn remove(self, path: &Path, reason: &'static str) {
        if matches!(self, Self::Remove) {
            best_effort_remove_owned(path, reason);
        }
    }
}

fn write_and_sync_temp_file(
    target_path: &Path,
    bytes: &[u8],
    failed_artifacts: FailedCommitArtifacts,
) -> Result<PathBuf, KumoError> {
    let (tmp_path, mut tmp) = create_unique_temp_file(target_path)?;

    let write_and_sync = (|| -> Result<(), KumoError> {
        tmp.write_all(bytes)
            .map_err(|e| KumoError::store(format!("write {}", tmp_path.display()), e))?;
        tmp.sync_all()
            .map_err(|e| KumoError::store(format!("sync {}", tmp_path.display()), e))?;
        Ok(())
    })();

    // Close the file handle before renaming or removing on Windows.
    drop(tmp);

    if let Err(err) = write_and_sync {
        if matches!(failed_artifacts, FailedCommitArtifacts::Remove) {
            let _ = fs::remove_file(&tmp_path);
        }
        return Err(err);
    }

    Ok(tmp_path)
}

fn acquire_exclusive_lock(dir: &Path, create_new: bool) -> Result<fs::File, KumoError> {
    let lock_path = dir.join(LOCK_FILE_NAME);
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) => {
            if create_new {
                return Err(KumoError::store_msg(format!(
                    "lock file already exists at {}",
                    lock_path.display()
                )));
            }
            if !is_regular_file(&meta) {
                return Err(KumoError::store_msg(format!(
                    "frontier lock path {} is not a regular file",
                    lock_path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(KumoError::store(
                format!("inspect {}", lock_path.display()),
                err,
            ));
        }
    }

    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true).truncate(false);
    }

    let lock_file = options
        .open(&lock_path)
        .map_err(|e| KumoError::store(format!("open {}", lock_path.display()), e))?;

    match lock_file.try_lock() {
        Ok(()) => Ok(lock_file),
        Err(fs::TryLockError::WouldBlock) => Err(KumoError::store_msg(format!(
            "frontier directory {} is already locked by another FileFrontier instance",
            dir.display()
        ))),
        Err(fs::TryLockError::Error(err)) => Err(KumoError::store(
            format!("lock {}", lock_path.display()),
            err,
        )),
    }
}

struct DirScan {
    has_manifest: bool,
    v2_snaps: Vec<(u64, PathBuf)>,
    v2_snap_tmps: Vec<(u64, PathBuf)>,
    v2_manifest_tmps: Vec<PathBuf>,
    v1_roots: Vec<String>,
    invalid_v2_artifacts: Vec<String>,
}

impl DirScan {
    fn validate(&self, dir: &Path, had_lock: bool) -> Result<(), KumoError> {
        if !self.invalid_v2_artifacts.is_empty() {
            return Err(KumoError::store_msg(format!(
                "invalid or non-regular frontier artifacts in {}: {}",
                dir.display(),
                self.invalid_v2_artifacts.join(", ")
            )));
        }
        if self.v1_roots.is_empty() {
            return Ok(());
        }
        if had_lock
            || self.has_manifest
            || !self.v2_snaps.is_empty()
            || !self.v2_snap_tmps.is_empty()
            || !self.v2_manifest_tmps.is_empty()
        {
            return Err(KumoError::store_msg(format!(
                "mixed legacy v1 and Format v2 artifacts in {}; stop all processes and recover manually",
                dir.display()
            )));
        }
        Err(legacy_v1_open_error(dir, &self.v1_roots))
    }
}
fn scan_frontier_dir(dir: &Path) -> Result<DirScan, KumoError> {
    let mut scan = DirScan {
        has_manifest: false,
        v2_snaps: Vec::new(),
        v2_snap_tmps: Vec::new(),
        v2_manifest_tmps: Vec::new(),
        v1_roots: Vec::new(),
        invalid_v2_artifacts: Vec::new(),
    };

    let entries = fs::read_dir(dir)
        .map_err(|e| KumoError::store(format!("read directory {}", dir.display()), e))?;

    for entry in entries {
        let entry = entry
            .map_err(|e| KumoError::store(format!("read directory entry {}", dir.display()), e))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if let Some(alias) = artifact_alias(name) {
            scan.invalid_v2_artifacts.push(alias);
            continue;
        }
        if !is_frontier_artifact(name) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| KumoError::store(format!("inspect {}", entry.path().display()), e))?;
        let regular = is_regular_file(&metadata);

        if name == "legacy-v1-backup" {
            scan.invalid_v2_artifacts.push(name.to_owned());
            continue;
        }
        if name == LOCK_FILE_NAME {
            if !regular {
                scan.invalid_v2_artifacts.push(name.to_string());
            }
            continue;
        }

        if name == MANIFEST_FILE_NAME {
            if !regular {
                scan.invalid_v2_artifacts.push(name.to_string());
            } else {
                scan.has_manifest = true;
            }
            continue;
        }

        if let Some(parsed) = parse_canonical_snapshot_filename(name) {
            if !regular {
                scan.invalid_v2_artifacts.push(name.to_string());
            } else {
                match parsed {
                    ParsedSnapshotGen::Valid(generation) => {
                        scan.v2_snaps.push((generation, entry.path()))
                    }
                    ParsedSnapshotGen::Invalid => scan.invalid_v2_artifacts.push(name.to_string()),
                }
            }
            continue;
        }

        if let Some(parsed) = parse_snapshot_temp_filename(name) {
            if !regular {
                scan.invalid_v2_artifacts.push(name.to_string());
            } else {
                match parsed {
                    ParsedSnapshotGen::Valid(generation) => {
                        scan.v2_snap_tmps.push((generation, entry.path()))
                    }
                    ParsedSnapshotGen::Invalid => scan.invalid_v2_artifacts.push(name.to_string()),
                }
            }
            continue;
        }

        if is_manifest_temp_filename(name) {
            if !regular {
                scan.invalid_v2_artifacts.push(name.to_string());
            } else {
                scan.v2_manifest_tmps.push(entry.path());
            }
            continue;
        }

        if is_legacy_v1_filename(name) {
            if !regular {
                scan.invalid_v2_artifacts.push(name.to_string());
            } else {
                scan.v1_roots.push(name.to_string());
            }
        }
    }

    Ok(scan)
}

fn legacy_v1_open_error(dir: &Path, v1_roots: &[String]) -> KumoError {
    if v1_roots.iter().any(|name| name == LEGACY_QUEUE_FILE) {
        let queue_path = dir.join(LEGACY_QUEUE_FILE);
        match fs::read(&queue_path) {
            Ok(bytes) => {
                if let Err(err) = serde_json::from_slice::<Vec<StoredFrontierRequest>>(&bytes) {
                    return KumoError::store(
                        "parse queue.json (legacy v1 frontier directory requires offline FileFrontier::migrate_legacy)",
                        err,
                    );
                }
            }
            Err(err) => {
                return KumoError::store("read queue.json", err);
            }
        }
    }

    let has_queue = v1_roots.iter().any(|name| name == LEGACY_QUEUE_FILE);
    let has_seen = v1_roots.iter().any(|name| name == LEGACY_SEEN_FILE);
    let has_leases = v1_roots.iter().any(|name| name == LEGACY_LEASES_FILE);
    let has_dead_letters = v1_roots.iter().any(|name| name == LEGACY_DEAD_LETTERS_FILE);

    let is_complete_layout = has_queue && has_seen && (has_leases == has_dead_letters);
    if is_complete_layout {
        KumoError::store_msg(format!(
            "legacy v1 frontier directory detected at {}; automatic in-place migration is not performed; stop all older Kumo processes, create an external verified backup, and migrate offline into a new destination directory with FileFrontier::migrate_legacy",
            dir.display()
        ))
    } else {
        KumoError::store_msg(format!(
            "incomplete legacy v1 frontier directory detected at {} (found: {}); inspect and recover manually or restore a complete external backup before migrating with FileFrontier::migrate_legacy",
            dir.display(),
            v1_roots.join(", ")
        ))
    }
}

fn read_and_validate_v2_state(
    dir: &Path,
) -> Result<
    (
        FormatV2Manifest,
        FormatV2Snapshot,
        Vec<FrontierRequest>,
        Vec<FrontierRequest>,
    ),
    KumoError,
> {
    let manifest_path = dir.join(MANIFEST_FILE_NAME);
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|e| KumoError::store(format!("inspect {}", manifest_path.display()), e))?;
    if !is_regular_file(&manifest_meta) {
        return Err(KumoError::store_msg(format!(
            "{} is not a regular file",
            manifest_path.display()
        )));
    }

    let manifest_bytes =
        fs::read(&manifest_path).map_err(|e| KumoError::store("read manifest.json", e))?;
    let manifest: FormatV2Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| KumoError::store("parse manifest.json", e))?;

    if manifest.format_version != FORMAT_VERSION {
        return Err(KumoError::store_msg(format!(
            "unsupported frontier format_version {} in manifest.json (expected {FORMAT_VERSION})",
            manifest.format_version
        )));
    }
    if manifest.generation == 0 {
        return Err(KumoError::store_msg(
            "invalid manifest.json: generation must be >= 1",
        ));
    }
    if let Some(prev) = manifest.previous_generation
        && (prev == 0 || prev >= manifest.generation)
    {
        return Err(KumoError::store_msg(format!(
            "invalid manifest.json: previous_generation {prev} must be in 1..{}",
            manifest.generation
        )));
    }

    let expected_snapshot_file = canonical_snapshot_filename(manifest.generation);
    if manifest.snapshot.file != expected_snapshot_file {
        return Err(KumoError::store_msg(format!(
            "invalid manifest.json: snapshot filename must be '{expected_snapshot_file}'"
        )));
    }

    let expected_len = usize::try_from(manifest.snapshot.bytes).map_err(|_| {
        KumoError::store_msg(format!(
            "invalid manifest.json: snapshot byte length {} exceeds addressable memory",
            manifest.snapshot.bytes
        ))
    })?;

    let snapshot_path = dir.join(&expected_snapshot_file);
    let snapshot_meta = fs::symlink_metadata(&snapshot_path)
        .map_err(|e| KumoError::store(format!("inspect {}", snapshot_path.display()), e))?;
    if !is_regular_file(&snapshot_meta) {
        return Err(KumoError::store_msg(format!(
            "snapshot {} is not a regular file",
            snapshot_path.display()
        )));
    }
    if snapshot_meta.len() != manifest.snapshot.bytes {
        return Err(KumoError::store_msg(format!(
            "snapshot {} length mismatch: metadata reports {} bytes, manifest expects {} bytes",
            expected_snapshot_file,
            snapshot_meta.len(),
            manifest.snapshot.bytes
        )));
    }

    let snapshot_bytes = fs::read(&snapshot_path)
        .map_err(|e| KumoError::store(format!("read {expected_snapshot_file}"), e))?;
    if snapshot_bytes.len() != expected_len {
        return Err(KumoError::store_msg(format!(
            "snapshot {} length mismatch after read: read {} bytes, manifest expects {} bytes",
            expected_snapshot_file,
            snapshot_bytes.len(),
            expected_len
        )));
    }

    let actual_crc = crc32_ieee(&snapshot_bytes);
    if actual_crc != manifest.snapshot.crc32 {
        return Err(KumoError::store_msg(format!(
            "snapshot {} CRC32 mismatch: computed {actual_crc:#010x}, manifest expects {:#010x}",
            expected_snapshot_file, manifest.snapshot.crc32
        )));
    }

    let snapshot: FormatV2Snapshot =
        decode_with_request_shape::<_, ObjectShape<SnapshotRequestsShape>>(
            &snapshot_bytes,
            format!("parse {expected_snapshot_file}"),
        )?;

    if snapshot.format_version != FORMAT_VERSION {
        return Err(KumoError::store_msg(format!(
            "unsupported snapshot format_version {} in {} (expected {FORMAT_VERSION})",
            snapshot.format_version, expected_snapshot_file
        )));
    }
    if snapshot.generation != manifest.generation {
        return Err(KumoError::store_msg(format!(
            "snapshot {} generation {} does not match manifest generation {}",
            expected_snapshot_file, snapshot.generation, manifest.generation
        )));
    }

    let queue: Vec<FrontierRequest> = snapshot
        .queue
        .iter()
        .cloned()
        .map(load_request)
        .collect::<Result<_, _>>()?;
    validate_stored_leases(&snapshot.leases)?;
    let recovered_leases = snapshot
        .leases
        .iter()
        .map(|lease| load_request(lease.request.clone()))
        .collect::<Result<_, _>>()?;
    validate_stored_dead_letters(&snapshot.dead_letters)?;

    Ok((manifest, snapshot, queue, recovered_leases))
}

fn best_effort_remove_owned(path: &Path, reason: &'static str) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            target: crate::logging::target::CRAWL,
            event = "frontier.file.gc_remove_failed",
            path = %path.display(),
            reason,
            error = %err,
            "failed to remove owned Format v2 artifact"
        );
    }
}

fn gc_retained_snapshots(dir: &Path, current_gen: u64, previous_gen: Option<u64>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(
                target: crate::logging::target::CRAWL,
                event = "frontier.file.gc_scan_failed",
                dir = %dir.display(),
                error = %err,
                "failed to scan frontier directory for old generation GC"
            );
            return;
        }
    };

    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !is_regular_file(&metadata) {
            continue;
        }
        if let Some(ParsedSnapshotGen::Valid(generation)) = parse_canonical_snapshot_filename(name)
            && generation < current_gen
            && Some(generation) != previous_gen
        {
            best_effort_remove_owned(&entry.path(), "old_generation_gc");
        }
    }
}

enum CommitError {
    /// Failed before `manifest.json` switched. Committed on-disk state is unchanged.
    PreCommit(KumoError),
    /// `manifest.json` rename succeeded and the new generation is visible on disk,
    /// but post-commit parent-directory sync failed. Power-loss durability is
    /// uncertain; callers must not claim rollback or hand out a lease.
    PostCommitSyncUncertain(KumoError),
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
    disk: CommitCursor,
}

struct CommitCursor {
    /// Authoritative generation on disk, or zero before the first commit.
    generation: u64,
    /// Next candidate after committed and orphaned generations.
    next_generation: u64,
}

impl CommitCursor {
    fn commit(
        &mut self,
        dir: &Path,
        snapshot: FormatV2Snapshot,
        failed_artifacts: FailedCommitArtifacts,
    ) -> Result<(), CommitError> {
        let next_gen = self.next_generation;
        if next_gen == 0 {
            return Err(CommitError::PreCommit(KumoError::store_msg(
                "invalid next frontier snapshot generation 0",
            )));
        }
        let following_gen = next_gen.checked_add(1).ok_or_else(|| {
            CommitError::PreCommit(KumoError::store_msg(
                "frontier snapshot generation overflow",
            ))
        })?;

        let snap_file_name = canonical_snapshot_filename(next_gen);
        let snap_path = dir.join(&snap_file_name);
        match fs::symlink_metadata(&snap_path) {
            Ok(_) => {
                return Err(CommitError::PreCommit(KumoError::store_msg(format!(
                    "refusing to overwrite existing snapshot {}",
                    snap_path.display()
                ))));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CommitError::PreCommit(KumoError::store(
                    format!("inspect {}", snap_path.display()),
                    err,
                )));
            }
        }

        let snapshot_bytes = serde_json::to_vec(&snapshot)
            .map_err(|e| CommitError::PreCommit(KumoError::store("serialize snapshot", e)))?;
        let snapshot_len = u64::try_from(snapshot_bytes.len()).map_err(|_| {
            CommitError::PreCommit(KumoError::store_msg(
                "serialized snapshot length exceeds u64",
            ))
        })?;
        let snapshot_crc32 = crc32_ieee(&snapshot_bytes);

        let previous_generation = if self.generation >= 1 {
            Some(self.generation)
        } else {
            None
        };
        let manifest = FormatV2Manifest {
            format_version: FORMAT_VERSION,
            generation: next_gen,
            previous_generation,
            snapshot: ManifestSnapshotRef {
                file: snap_file_name,
                bytes: snapshot_len,
                crc32: snapshot_crc32,
            },
        };
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|e| CommitError::PreCommit(KumoError::store("serialize manifest", e)))?;

        // Step 1: Write and sync immutable snapshot staging file.
        let snap_tmp = write_and_sync_temp_file(&snap_path, &snapshot_bytes, failed_artifacts)
            .map_err(CommitError::PreCommit)?;

        // Step 2: Publish canonical immutable snapshot file (never overwriting existing).
        if let Err(err) = fs::rename(&snap_tmp, &snap_path) {
            failed_artifacts.remove(&snap_tmp, "pre_commit_snap_rename_failed");
            return Err(CommitError::PreCommit(KumoError::store(
                format!("rename {}", snap_path.display()),
                err,
            )));
        }

        // Advance `next_generation` immediately once `snap_path` is published so
        // no later in-process commit can ever reuse or overwrite this filename,
        // even if a subsequent step fails before `manifest.json` switches.
        self.next_generation = following_gen;

        // Step 3: Sync parent directory so the snapshot entry is durable before
        // `manifest.json` points to it (no-op on non-Unix).
        if let Err(err) = sync_parent_dir(&snap_path) {
            failed_artifacts.remove(&snap_path, "pre_commit_snap_dir_sync_failed");
            return Err(CommitError::PreCommit(err));
        }

        // Step 4: Write and sync manifest staging file.
        let manifest_path = dir.join(MANIFEST_FILE_NAME);
        let manifest_tmp =
            match write_and_sync_temp_file(&manifest_path, &manifest_bytes, failed_artifacts) {
                Ok(tmp) => tmp,
                Err(err) => {
                    failed_artifacts.remove(&snap_path, "pre_commit_manifest_stage_failed");
                    return Err(CommitError::PreCommit(err));
                }
            };

        // Step 5: Authoritative commit point — atomically replace `manifest.json`.
        if let Err(err) = fs::rename(&manifest_tmp, &manifest_path) {
            failed_artifacts.remove(&manifest_tmp, "pre_commit_manifest_rename_failed");
            failed_artifacts.remove(&snap_path, "pre_commit_manifest_rename_failed");
            return Err(CommitError::PreCommit(KumoError::store(
                format!("rename {}", manifest_path.display()),
                err,
            )));
        }

        // Visible commit succeeded: advance committed generation tracking to match disk.
        self.generation = next_gen;

        // Step 6: Post-commit parent-directory sync (no-op on non-Unix).
        if let Err(err) = sync_parent_dir(&manifest_path) {
            tracing::error!(
                target: crate::logging::target::CRAWL,
                event = "frontier.file.post_commit_sync_uncertain",
                stage = "post_commit_sync_uncertain",
                dir = %dir.display(),
                generation = next_gen,
                error = %err,
                "manifest commit is visible on disk, but post-commit parent directory sync failed; skipping GC"
            );
            return Err(CommitError::PostCommitSyncUncertain(err));
        }

        // Step 7: Bounded K=2 diagnostic retention GC (only after Step 6 succeeded).
        gc_retained_snapshots(dir, self.generation, previous_generation);

        Ok(())
    }
}

impl FrontierState {
    fn commit_snapshot(&mut self, dir: &Path) -> Result<(), CommitError> {
        let snapshot = FormatV2Snapshot {
            format_version: FORMAT_VERSION,
            generation: self.disk.next_generation,
            lease_count: self.lease_count,
            queue: self.queue.iter().map(StoredFrontierRequest::from).collect(),
            leases: self.leases.iter().map(ActiveLease::to_stored).collect(),
            dead_letters: self.dead_letters.clone(),
            seen: self.seen_exact.iter().cloned().collect(),
        };
        self.disk
            .commit(dir, snapshot, FailedCommitArtifacts::Remove)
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

    fn reclaim_expired_leases_reversible(&mut self, now: SystemTime) -> Vec<ReclaimedLeaseMeta> {
        let mut retained = Vec::with_capacity(self.leases.len());
        let mut reclaimed = Vec::new();

        for (original_index, lease) in self.leases.drain(..).enumerate() {
            if lease.is_expired(now) {
                self.queue.push_back(lease.request);
                reclaimed.push(ReclaimedLeaseMeta {
                    original_index,
                    id: lease.id,
                    expires_at_ms: lease.expires_at_ms,
                    expires_at: lease.expires_at,
                    delivery_count: lease.delivery_count,
                });
            } else {
                retained.push(lease);
            }
        }

        self.leases = retained;
        reclaimed
    }

    fn rollback_reclaimed_leases(&mut self, reclaimed: Vec<ReclaimedLeaseMeta>) {
        if reclaimed.is_empty() {
            return;
        }
        let mut restored = Vec::with_capacity(reclaimed.len());
        for meta in reclaimed.into_iter().rev() {
            if let Some(request) = self.queue.pop_back() {
                restored.push((
                    meta.original_index,
                    ActiveLease::new(
                        meta.id,
                        request,
                        meta.expires_at_ms,
                        meta.expires_at,
                        meta.delivery_count,
                    ),
                ));
            }
        }
        restored.reverse();
        for (original_index, lease) in restored {
            let index = original_index.min(self.leases.len());
            self.leases.insert(index, lease);
        }
    }

    fn allocate_lease_id(&mut self, now: SystemTime) -> Result<FrontierLeaseId, KumoError> {
        let sequence = self.lease_count;
        let next_count = self
            .lease_count
            .checked_add(1)
            .ok_or_else(|| KumoError::store_msg("frontier lease sequence overflow"))?;
        self.lease_count = next_count;
        let now_ms = system_time_to_ms(now).unwrap_or(0);
        Ok(FrontierLeaseId::new(format!("file-{now_ms}-{sequence}")))
    }

    fn remove_lease_with_index(
        &mut self,
        lease_id: &FrontierLeaseId,
    ) -> Option<(usize, ActiveLease)> {
        let index = self.leases.iter().position(|lease| &lease.id == lease_id)?;
        Some((index, self.leases.remove(index)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyLayout {
    PublishedV050TwoFile,
    MainFourFile,
}

impl LegacyLayout {
    fn files(self) -> &'static [&'static str] {
        match self {
            Self::PublishedV050TwoFile => &[LEGACY_QUEUE_FILE, LEGACY_SEEN_FILE],
            Self::MainFourFile => &LEGACY_FILES,
        }
    }
}

fn migration_path(path: &Path, label: &str) -> Result<PathBuf, KumoError> {
    let invalid = || KumoError::store_msg(format!("ambiguous {label} path '{}'", path.display()));
    if !matches!(path.components().next_back(), Some(Component::Normal(_)))
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(invalid());
    }

    #[cfg(windows)]
    {
        use std::path::Prefix;
        for part in path.components() {
            match part {
                Component::Prefix(prefix)
                    if !path.is_absolute()
                        || !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
                {
                    return Err(invalid());
                }
                Component::Normal(name) => {
                    let name = name.to_string_lossy();
                    if name.ends_with(['.', ' ']) || name.contains(':') {
                        return Err(invalid());
                    }
                }
                _ => {}
            }
        }
        if path.has_root() && !path.is_absolute() {
            return Err(invalid());
        }
    }

    std::path::absolute(path).map_err(|e| KumoError::store(format!("resolve {label} path"), e))
}

fn is_link_or_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn is_regular_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && !is_link_or_reparse_point(metadata)
}

fn canonical_migration_dir(path: &Path, label: &str) -> Result<PathBuf, KumoError> {
    // Inspect each ancestor in root-to-leaf order so traversal never goes
    // through a symlink, junction, or other Windows reparse point.
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev().filter(|p| p.has_root()) {
        let metadata = fs::symlink_metadata(ancestor).map_err(|e| {
            KumoError::store(
                format!("inspect {label} directory {}", ancestor.display()),
                e,
            )
        })?;
        if !metadata.is_dir() || is_link_or_reparse_point(&metadata) {
            return Err(KumoError::store_msg(format!(
                "{label} directory '{}' must be a real directory",
                ancestor.display()
            )));
        }
    }
    let canonical = fs::canonicalize(path)
        .map_err(|e| KumoError::store(format!("canonicalize {label} directory"), e))?;
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let drive = |path: &Path| match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    Some(letter.to_ascii_uppercase())
                }
                _ => None,
            },
            _ => None,
        };
        if drive(&canonical).is_none()
            || drive(&canonical) != drive(path)
            || canonical.components().skip(1).ne(path.components().skip(1))
        {
            return Err(KumoError::store_msg(format!(
                "{label} must use its direct canonical local drive path"
            )));
        }
    }
    Ok(canonical)
}

fn supported_migration_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_MIGRATION_NAME_LEN
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return false;
    }
    // Keep the reservation and its destination unambiguous on Windows.
    let upper = name.to_ascii_uppercase();
    !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].iter().any(|prefix| {
            upper
                .strip_prefix(*prefix)
                .is_some_and(|suffix| suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
        })
}

fn migration_reservation_path(dir: &Path) -> Option<PathBuf> {
    let name = dir.file_name()?.to_str()?;
    #[cfg(windows)]
    let name = name.trim_end_matches(['.', ' ']);
    // Probe plausible aliases too, without appending to arbitrarily long
    // ordinary frontier names. Migration itself accepts short ASCII names.
    if name.len() > 3 * MAX_MIGRATION_NAME_LEN || name.chars().nth(MAX_MIGRATION_NAME_LEN).is_some()
    {
        return None;
    }
    Some(dir.with_file_name(format!("{MIGRATION_RESERVATION_PREFIX}{name}")))
}

fn migration_destination_name(dir: &Path) -> Result<&str, KumoError> {
    dir.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| supported_migration_name(name))
        .ok_or_else(|| KumoError::store_msg(
            "migration destination name must use 1 to 64 ASCII letters, digits, hyphens or underscores and must not be a device name",
        ))
}

fn migration_marker_contents(dir: &Path) -> Result<String, KumoError> {
    let name = migration_destination_name(dir)?;
    Ok(format!("{MIGRATION_MARKER_VERSION}\n{name}\n"))
}

fn marker_matches(file: &fs::File, expected: &[u8]) -> std::io::Result<bool> {
    let mut contents = Vec::with_capacity(expected.len() + 1);
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut contents)?;
    Ok(contents == expected)
}

fn has_migration_reservation(dir: &Path) -> Result<bool, KumoError> {
    let Some(path) = migration_reservation_path(dir) else {
        return Ok(false);
    };
    let contextual = |err| {
        KumoError::store(
            format!("read migration reservation {}", path.display()),
            err,
        )
    };
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(contextual(err)),
    };
    if !is_regular_file(&metadata) || fs::canonicalize(&path).map_err(contextual)? != path {
        return Err(KumoError::store_msg(format!(
            "invalid or aliased migration reservation {}",
            path.display()
        )));
    }
    let file = fs::File::open(&path).map_err(contextual)?;
    if !marker_matches(&file, migration_marker_contents(dir)?.as_bytes()).map_err(contextual)? {
        return Err(KumoError::store_msg(format!(
            "malformed migration reservation {}",
            path.display()
        )));
    }
    Ok(true)
}

fn incomplete_migration(dir: &Path) -> KumoError {
    KumoError::store_msg(format!(
        "migration reservation for {} has no valid committed destination; keep it offline for inspection",
        dir.display()
    ))
}

fn check_missing_frontier_reservation(dir: &Path) -> Result<(), KumoError> {
    // Check the first missing directory below an existing parent before
    // create_dir_all can create it, even when opening a nested path.
    for missing in dir.ancestors() {
        let Some(parent) = missing.parent() else {
            break;
        };
        let Some(name) = missing.file_name() else {
            continue;
        };
        let parent = match fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(KumoError::store("resolve frontier directory parent", err)),
        };
        let candidate = parent.join(name);
        return if has_migration_reservation(&candidate)? {
            Err(incomplete_migration(&candidate))
        } else {
            Ok(())
        };
    }
    Ok(())
}

fn reserve_migration_destination(dir: &Path) -> Result<(), KumoError> {
    let path = migration_reservation_path(dir)
        .ok_or_else(|| KumoError::store_msg("unsupported migration reservation path"))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| {
            KumoError::store(
                format!("create migration reservation {}", path.display()),
                e,
            )
        })?;
    file.write_all(migration_marker_contents(dir)?.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| {
            KumoError::store(format!("write migration reservation {}", path.display()), e)
        })?;
    sync_parent_dir(&path)
}

fn require_absent_destination(path: &Path) -> Result<(), KumoError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(KumoError::store_msg(format!(
            "destination '{}' already exists",
            path.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(KumoError::store(
            format!("inspect destination {}", path.display()),
            err,
        )),
    }
}

fn require_disjoint_dirs(a: &Path, b: &Path) -> Result<(), KumoError> {
    let overlap = a.starts_with(b) || b.starts_with(a);
    #[cfg(unix)]
    let overlap = overlap || directory_contains_alias(a, b)? || directory_contains_alias(b, a)?;
    if overlap {
        return Err(KumoError::store_msg(format!(
            "migration directories '{}' and '{}' overlap",
            a.display(),
            b.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn directory_contains_alias(directory: &Path, path: &Path) -> Result<bool, KumoError> {
    use std::os::unix::fs::MetadataExt;
    let inspect = |path: &Path| {
        fs::metadata(path).map_err(|e| KumoError::store(format!("inspect {}", path.display()), e))
    };
    let directory = inspect(directory)?;
    for ancestor in path.ancestors() {
        let metadata = inspect(ancestor)?;
        if (directory.dev(), directory.ino()) == (metadata.dev(), metadata.ino()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn require_separate_destination(input: &Path, parent: &Path) -> Result<(), KumoError> {
    let overlap = parent.starts_with(input);
    #[cfg(unix)]
    let overlap = overlap || directory_contains_alias(input, parent)?;
    if overlap {
        return Err(KumoError::store_msg(format!(
            "destination parent '{}' is inside migration input '{}'",
            parent.display(),
            input.display()
        )));
    }
    Ok(())
}
fn inspect_legacy_dir(canon_dir: &Path, label: &str) -> Result<LegacyLayout, KumoError> {
    let entries = fs::read_dir(canon_dir).map_err(|e| {
        KumoError::store(format!("read {label} directory {}", canon_dir.display()), e)
    })?;

    let mut has_queue = false;
    let mut has_seen = false;
    let mut has_leases = false;
    let mut has_dead_letters = false;

    for entry in entries {
        let entry = entry.map_err(|e| {
            KumoError::store(
                format!("read {label} directory entry {}", canon_dir.display()),
                e,
            )
        })?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if artifact_alias(name).is_some() {
            return Err(KumoError::store_msg(format!(
                "{label} directory contains a noncanonical frontier artifact name"
            )));
        }
        let is_v2_artifact = is_frontier_artifact(name) && !is_legacy_v1_filename(name);
        if is_v2_artifact {
            return Err(KumoError::store_msg(format!(
                "{label} directory '{}' contains Format v2 artifact '{name}'; mixed v1/v2 or already-migrated state is rejected",
                canon_dir.display()
            )));
        }

        if is_legacy_v1_temp_filename(name) {
            return Err(KumoError::store_msg(format!(
                "{label} directory '{}' contains legacy temporary file '{name}'; ensure all older Kumo processes are stopped and no interrupted flush remains",
                canon_dir.display()
            )));
        }

        if is_legacy_v1_filename(name) {
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|e| KumoError::store(format!("inspect {}", entry.path().display()), e))?;
            if !is_regular_file(&metadata) {
                return Err(KumoError::store_msg(format!(
                    "{label} legacy artifact '{name}' in '{}' is not a regular file (symlinks and directories are rejected)",
                    canon_dir.display()
                )));
            }
            let canon_child = fs::canonicalize(entry.path()).map_err(|e| {
                KumoError::store(format!("canonicalize {}", entry.path().display()), e)
            })?;
            if canon_child != entry.path() {
                return Err(KumoError::store_msg(format!(
                    "{label} legacy artifact '{name}' escapes '{}'",
                    canon_dir.display()
                )));
            }
            match name {
                LEGACY_QUEUE_FILE => has_queue = true,
                LEGACY_SEEN_FILE => has_seen = true,
                LEGACY_LEASES_FILE => has_leases = true,
                LEGACY_DEAD_LETTERS_FILE => has_dead_letters = true,
                _ => {}
            }
        }
    }

    match (has_queue, has_seen, has_leases, has_dead_letters) {
        (true, true, false, false) => Ok(LegacyLayout::PublishedV050TwoFile),
        (true, true, true, true) => Ok(LegacyLayout::MainFourFile),
        _ => Err(KumoError::store_msg(format!(
            "{label} directory '{}' does not match a complete supported legacy layout (accepted: published 0.5.0 queue.json + seen.json, or complete main queue.json + seen.json + leases.json + dead_letters.json)",
            canon_dir.display()
        ))),
    }
}

fn open_legacy_file(canon_dir: &Path, filename: &str, label: &str) -> Result<fs::File, KumoError> {
    let path = canon_dir.join(filename);
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| KumoError::store(format!("inspect {label} {filename}"), e))?;
    if !is_regular_file(&meta) {
        return Err(KumoError::store_msg(format!(
            "{label} file '{}' is not a regular file",
            path.display()
        )));
    }
    let canon_path = fs::canonicalize(&path)
        .map_err(|e| KumoError::store(format!("canonicalize {label} {filename}"), e))?;
    if canon_path != path {
        return Err(KumoError::store_msg(format!(
            "{label} file '{filename}' escapes '{}'",
            canon_dir.display()
        )));
    }
    let file = fs::File::open(&canon_path)
        .map_err(|e| KumoError::store(format!("open {label} {filename}"), e))?;
    let opened = file
        .metadata()
        .map_err(|e| KumoError::store(format!("inspect opened {label} {filename}"), e))?;
    if !is_regular_file(&opened) {
        return Err(KumoError::store_msg(format!(
            "opened {label} {filename} is not a regular file"
        )));
    }
    #[cfg(unix)]
    if file_identity(&opened) != file_identity(&meta) {
        return Err(KumoError::store_msg(format!(
            "{label} {filename} changed during open"
        )));
    }
    Ok(file)
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(unix)]
fn verify_backup_file_identity(source: &[fs::File], backup: &[fs::File]) -> Result<(), KumoError> {
    let opened_identity = |file: &fs::File| {
        file.metadata()
            .map(|metadata| file_identity(&metadata))
            .map_err(|e| KumoError::store("inspect opened legacy file identity", e))
    };
    let source_ids = source
        .iter()
        .map(opened_identity)
        .collect::<Result<HashSet<_>, _>>()?;
    for file in backup {
        if source_ids.contains(&opened_identity(file)?) {
            return Err(KumoError::store_msg(
                "legacy source and verified backup share a file identity",
            ));
        }
    }
    Ok(())
}

fn read_legacy_file(mut file: fs::File, filename: &str, label: &str) -> Result<Vec<u8>, KumoError> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| KumoError::store(format!("read {label} {filename}"), e))?;
    Ok(bytes)
}

struct FileFrontierStorage {
    dir: PathBuf,
    storage_dir: PathBuf,
    health_latch: HealthLatch,
    terminal_counts: OnceLock<(usize, usize)>,
    _lock_file: fs::File,
}

impl FileFrontierStorage {
    fn check_terminal(&self) -> Result<(), KumoError> {
        if self.terminal_counts.get().is_some() {
            return Err(BlockingTransaction::terminal_error());
        }
        Ok(())
    }

    fn check_health(&self) -> Result<(), KumoError> {
        self.check_terminal()?;
        self.health_latch.check()
    }
}

enum BlockingPhase {
    Queued,
    Running { queued: usize, seen: usize },
    Finished,
}

struct BlockingTransaction {
    state: OwnedMutexGuard<FrontierState>,
    storage: Arc<FileFrontierStorage>,
    phase: BlockingPhase,
}

impl BlockingTransaction {
    fn run<T>(
        &mut self,
        operation: impl FnOnce(&mut FrontierState, &FileFrontierStorage) -> T,
    ) -> T {
        self.phase = BlockingPhase::Running {
            queued: self.state.queue.len(),
            seen: self.state.seen_exact.len(),
        };
        let result = operation(&mut self.state, &self.storage);
        self.phase = BlockingPhase::Finished;
        result
    }

    fn dispatch_error() -> KumoError {
        KumoError::store_msg("FileFrontier persistence task was discarded before execution")
    }

    fn terminal_error() -> KumoError {
        KumoError::store_msg("FileFrontier persistence task panicked; drop and reopen the frontier")
    }

    fn join_error(error: JoinError) -> KumoError {
        // Transaction drop publishes health while it still owns admission.
        if error.is_cancelled() {
            Self::dispatch_error()
        } else {
            Self::terminal_error()
        }
    }
}

impl Drop for BlockingTransaction {
    fn drop(&mut self) {
        match self.phase {
            BlockingPhase::Queued => self
                .storage
                .health_latch
                .latch_owned(Self::dispatch_error()),
            BlockingPhase::Running { queued, seen } => {
                // The commit outcome may be unknown. Publish terminal health before
                // releasing the guard, keeping only pre-operation diagnostic counts.
                let _ = self.storage.terminal_counts.set((queued, seen));
            }
            BlockingPhase::Finished => {}
        }
    }
}

/// File-backed frontier that persists queue state to disk in crash-consistent
/// Format v2 so a crawl can be resumed after a process crash or intentional stop.
///
/// Format v2 directory layout inside `dir`:
/// - `frontier.lock`                 — cooperative exclusive OS lock (`fs::File::try_lock`), held by the frontier and its outstanding transactions
/// - `manifest.json`                 — authoritative commit pointer with generation, explicit previous generation, canonical snapshot filename, byte length, and IEEE CRC32
/// - `snapshot-{generation:020}.json` — immutable generation snapshots containing pending queue, in-flight leases, dead letters, lease sequence counter, and exact seen dedup keys
///
/// Each commit writes and `sync_all()`s a new canonical snapshot staging file,
/// publishes it without overwriting any prior generation, syncs the parent
/// directory on Unix, writes and `sync_all()`s a manifest staging file,
/// atomically renames `manifest.json` as the single commit point, and syncs the
/// parent directory on Unix before performing bounded `K = 2` retention GC
/// (retaining current and immediately preceding committed generations as a
/// diagnostic/retention policy).
///
/// On Windows, `sync_parent_dir` is a no-op because unprivileged directory
/// `FlushFileBuffers` is unavailable; Format v2 protects against process
/// crashes but does not claim an unqualified Windows power-loss durability
/// barrier.
///
/// Pre-commit failures roll back in-memory queue, dedup, counter, expired-lease
/// reclaim, and lease ownership transitions cleanly and latch the error.
/// Post-commit parent-directory sync failures keep RAM aligned with the already
/// visible `manifest.json`, skip GC, latch the error, and never hand out a
/// lease following uncertain persistence.
///
/// Async operations that persist state require a Tokio runtime. Each blocking
/// transaction owns the state guard and directory lock through finalization,
/// even if the caller drops its future. [Self::open] and [Self::migrate_legacy]
/// are synchronous.
///
/// Legacy v1 directories (published `kumo 0.5.0` two-file or unreleased `main`
/// four-file layouts) are never auto-migrated in place by [`FileFrontier::open`].
/// Use [`FileFrontier::migrate_legacy`] offline with an operator-created
/// external backup and a fresh nonexistent destination directory.
///
/// # Example
/// ```rust,ignore
/// // Start a new crawl (or resume if Format v2 state already exists):
/// CrawlEngine::builder()
///     .frontier(FileFrontier::open("./crawl-state")?)
/// ```
pub struct FileFrontier {
    state: Arc<Mutex<FrontierState>>,
    storage: Arc<FileFrontierStorage>,
    flush_every: usize,
}

/// Snapshot of a [`FileFrontier`] in-memory state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFrontierState {
    /// Frontier directory containing `frontier.lock`, `manifest.json`, and canonical generation snapshots.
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
            .field("dir", &self.storage.dir)
            .field("flush_every", &self.flush_every)
            .finish()
    }
}

impl FileFrontier {
    /// Open a Format v2 frontier backed by `dir`.
    ///
    /// Acquires a cooperative exclusive lock on `frontier.lock` for the
    /// lifetime of the returned `FileFrontier` and its outstanding persistence
    /// transactions. Fresh directories do not write
    /// `manifest.json` or a snapshot until a flush or lease transition commits.
    ///
    /// Fails closed on corrupt, ambiguous, missing-manifest, mixed v1/v2, or
    /// legacy v1 directories (legacy directories must be migrated offline via
    /// [`FileFrontier::migrate_legacy`]).
    ///
    /// Uses an exact `HashSet` alongside the in-memory Bloom filter for
    /// enqueue deduplication — unlike [`MemoryFrontier`](crate::frontier::MemoryFrontier),
    /// deduplication checks have no Bloom false positives. Exact enqueue
    /// deduplication does not guarantee that every unique URL is visited or
    /// delivered exactly once (for example across retries, `dont_filter`
    /// requests, lease expiration/recovery, or crashes prior to a committed
    /// flush).
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, KumoError> {
        let requested_dir = dir.into();
        let dir = std::path::absolute(&requested_dir)
            .map_err(|e| KumoError::store("resolve frontier directory", e))?;

        match fs::metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(KumoError::store_msg("frontier path is not a directory")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                check_missing_frontier_reservation(&dir)?;
                fs::create_dir_all(&dir).map_err(|e| KumoError::store("create frontier dir", e))?;
            }
            Err(err) => return Err(KumoError::store("inspect frontier directory", err)),
        }
        let dir = fs::canonicalize(dir)
            .map_err(|e| KumoError::store("canonicalize frontier directory", e))?;
        let reserved_migration = has_migration_reservation(&dir)?;
        // Reject legacy state without adding a lock file to a migration input.
        let lock_exists = match fs::symlink_metadata(dir.join(LOCK_FILE_NAME)) {
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(KumoError::store("inspect frontier.lock", err)),
        };
        if !lock_exists {
            if reserved_migration {
                return Err(incomplete_migration(&dir));
            }
            scan_frontier_dir(&dir)?.validate(&dir, false)?;
        }

        let lock_file = acquire_exclusive_lock(&dir, false)?;
        let scan = scan_frontier_dir(&dir)?;
        scan.validate(&dir, lock_exists)?;
        if reserved_migration
            && (!scan.has_manifest
                || !marker_matches(&lock_file, migration_marker_contents(&dir)?.as_bytes())
                    .map_err(|e| KumoError::store("read migration marker in frontier.lock", e))?)
        {
            return Err(incomplete_migration(&dir));
        }
        let mut bloom =
            Bloom::new_for_fp_rate(BLOOM_CAPACITY, 0.001).expect("valid bloom filter parameters");

        if !scan.has_manifest {
            let has_high_snap_tmp = scan
                .v2_snap_tmps
                .iter()
                .any(|(generation, _)| *generation >= 2);
            let migration_started = lock_file
                .metadata()
                .map_err(|e| KumoError::store("inspect frontier.lock", e))?
                .len()
                != 0;
            if migration_started
                || !scan.v2_snaps.is_empty()
                || !scan.v2_manifest_tmps.is_empty()
                || has_high_snap_tmp
            {
                return Err(KumoError::store_msg(format!(
                    "missing manifest.json alongside Format v2 artifacts in {}; inspect the directory before reopening",
                    dir.display()
                )));
            }

            // Fresh directory: best-effort sweep any aborted generation-1 staging
            // temp file left before any snapshot or manifest existed.
            for (_, tmp_path) in &scan.v2_snap_tmps {
                tracing::warn!(
                    target: crate::logging::target::CRAWL,
                    event = "frontier.file.sweep_fresh_gen1_tmp",
                    path = %tmp_path.display(),
                    "removing aborted generation-1 snapshot staging temp in fresh frontier directory"
                );
                best_effort_remove_owned(tmp_path, "fresh_dir_gen1_tmp");
            }

            return Ok(Self::from_state(
                FrontierState {
                    queue: VecDeque::new(),
                    leases: Vec::new(),
                    dead_letters: Vec::new(),
                    seen_bloom: bloom,
                    seen_exact: HashSet::new(),
                    push_count: 0,
                    lease_count: 0,
                    disk: CommitCursor {
                        generation: 0,
                        next_generation: 1,
                    },
                },
                requested_dir,
                dir,
                lock_file,
            ));
        }

        // Valid Format v2 directory with authoritative `manifest.json`.
        let (manifest, snapshot, loaded_queue, recovered_leases) =
            read_and_validate_v2_state(&dir)?;
        if let Some(previous) = manifest.previous_generation
            && !scan
                .v2_snaps
                .iter()
                .any(|(generation, _)| *generation == previous)
        {
            return Err(KumoError::store_msg(
                "missing previous committed frontier snapshot",
            ));
        }

        let mut seen_exact = HashSet::with_capacity(snapshot.seen.len());
        for key in snapshot.seen {
            bloom.set(&key);
            seen_exact.insert(key);
        }

        let mut queue: VecDeque<FrontierRequest> = loaded_queue.into();
        let had_leases = !recovered_leases.is_empty();
        for lease_req in recovered_leases.into_iter().rev() {
            queue.push_front(lease_req);
        }

        let max_observed_gen = scan
            .v2_snaps
            .iter()
            .map(|(generation, _)| *generation)
            .chain(std::iter::once(manifest.generation))
            .max()
            .unwrap_or(manifest.generation);
        let next_generation = max_observed_gen
            .checked_add(1)
            .ok_or_else(|| KumoError::store_msg("frontier snapshot generation overflow"))?;

        // Sweep exact Kumo-owned staging temps and future orphans. Older
        // snapshots are collected after the next successful commit.
        for (_, tmp_path) in &scan.v2_snap_tmps {
            best_effort_remove_owned(tmp_path, "open_stale_snap_tmp");
        }
        for tmp_path in &scan.v2_manifest_tmps {
            best_effort_remove_owned(tmp_path, "open_stale_manifest_tmp");
        }
        for (generation, snap_path) in &scan.v2_snaps {
            if *generation > manifest.generation {
                best_effort_remove_owned(snap_path, "open_non_retained_snapshot");
            }
        }

        let mut frontier_state = FrontierState {
            queue,
            leases: Vec::new(),
            dead_letters: snapshot.dead_letters,
            seen_bloom: bloom,
            seen_exact,
            push_count: 0,
            lease_count: snapshot.lease_count,
            disk: CommitCursor {
                generation: manifest.generation,
                next_generation,
            },
        };

        if had_leases {
            frontier_state
                .commit_snapshot(&dir)
                .map_err(|commit_err| match commit_err {
                    CommitError::PreCommit(err) | CommitError::PostCommitSyncUncertain(err) => err,
                })?;
        }

        Ok(Self::from_state(
            frontier_state,
            requested_dir,
            dir,
            lock_file,
        ))
    }

    fn from_state(
        state: FrontierState,
        dir: PathBuf,
        storage_dir: PathBuf,
        lock_file: fs::File,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            storage: Arc::new(FileFrontierStorage {
                dir,
                storage_dir,
                health_latch: HealthLatch::new(),
                terminal_counts: OnceLock::new(),
                _lock_file: lock_file,
            }),
            flush_every: DEFAULT_FLUSH_EVERY,
        }
    }

    /// Explicitly migrate a stopped legacy v1 frontier directory offline into a
    /// new Format v2 directory after verifying exact file presence and contents
    /// against an operator-created external backup.
    ///
    /// # Safety and Operational Preconditions
    /// - **All old-version Kumo processes using `source` MUST be stopped**
    ///   before creating `verified_backup` and invoking this function. Keep all
    ///   paths offline and in place until migration completes.
    /// - `source`, `destination`, and `verified_backup` must be distinct,
    ///   non-overlapping canonical directories without symlink escapes or
    ///   ambiguous paths. On Windows, use direct canonical local drive paths
    ///   and verify independently that the backup is a physical copy.
    /// - `source` and `verified_backup` are accessed strictly read-only and are
    ///   never modified, locked, renamed, or deleted.
    /// - `destination` must not exist yet, while its parent directory must
    ///   already exist. Its name must use 1 to 64 ASCII letters, digits, hyphens
    ///   or underscores and must not be a Windows device name.
    /// - Only the published `kumo 0.5.0` two-file layout (`queue.json` +
    ///   `seen.json`) and the complete unreleased `main` four-file layout
    ///   (`queue.json` + `seen.json` + `leases.json` + `dead_letters.json`)
    ///   are accepted. Partial, malformed, temporary-polluted, or mixed v1/v2
    ///   directories fail closed.
    /// - Exact file presence and raw bytes are verified between `source` and
    ///   `verified_backup`, and the same validated in-memory bytes are used to
    ///   construct Format v2 generation `1`.
    /// - Unix verifies source/backup file identity from the opened handles.
    ///   Windows verifies the layout and bytes.
    /// - A sibling reservation is synced before destination creation. Keep any
    ///   interrupted destination and marker in place for inspection, and
    ///   choose a new unused path for a retry. Successful migrations retain the
    ///   marker. Remove it manually only after confirmed success with all users
    ///   of the destination stopped.
    /// - Backup equality verifies only that `source` and `verified_backup`
    ///   matched byte-for-byte at migration time; it is **not** proof of
    ///   power-loss durability, historical consistency, or repair of an
    ///   already-torn legacy v1 directory.
    pub fn migrate_legacy(
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        verified_backup: impl AsRef<Path>,
    ) -> Result<(), KumoError> {
        let source = migration_path(source.as_ref(), "source")?;
        let backup = migration_path(verified_backup.as_ref(), "verified backup")?;
        let destination = migration_path(destination.as_ref(), "destination")?;
        let canon_source = canonical_migration_dir(&source, "source")?;
        let canon_backup = canonical_migration_dir(&backup, "verified backup")?;
        let canon_parent = canonical_migration_dir(
            destination
                .parent()
                .expect("absolute path with directory name"),
            "destination parent",
        )?;
        let canon_dest = canon_parent.join(migration_destination_name(&destination)?);
        require_disjoint_dirs(&canon_source, &canon_backup)?;
        require_separate_destination(&canon_source, &canon_parent)?;
        require_separate_destination(&canon_backup, &canon_parent)?;
        require_absent_destination(&canon_dest)?;
        let source_layout = inspect_legacy_dir(&canon_source, "source")?;
        let backup_layout = inspect_legacy_dir(&canon_backup, "verified_backup")?;
        if source_layout != backup_layout {
            return Err(KumoError::store_msg(
                "legacy layout mismatch between source and verified_backup (both must have the exact same 2-file or 4-file legacy file set)",
            ));
        }

        let names = source_layout.files();
        let open_inputs = |dir: &Path, label: &str| {
            names
                .iter()
                .map(|name| open_legacy_file(dir, name, label))
                .collect::<Result<Vec<_>, _>>()
        };
        let source_files = open_inputs(&canon_source, "source")?;
        let backup_files = open_inputs(&canon_backup, "verified backup")?;
        #[cfg(unix)]
        verify_backup_file_identity(&source_files, &backup_files)?;

        let mut verified_files = Vec::with_capacity(names.len());
        for (&filename, (source_file, backup_file)) in
            names.iter().zip(source_files.into_iter().zip(backup_files))
        {
            let source_bytes = read_legacy_file(source_file, filename, "source")?;
            let backup_bytes = read_legacy_file(backup_file, filename, "verified backup")?;
            if source_bytes != backup_bytes {
                return Err(KumoError::store_msg(format!(
                    "legacy file '{filename}' contents differ between source and verified_backup"
                )));
            }
            verified_files.push((filename, source_bytes));
        }
        let bytes_for = |target: &str| -> Result<&[u8], KumoError> {
            verified_files
                .iter()
                .find(|(name, _)| *name == target)
                .map(|(_, bytes)| bytes.as_slice())
                .ok_or_else(|| {
                    KumoError::store_msg(format!("missing verified legacy file '{target}'"))
                })
        };

        // Parse and strictly validate using the exact verified in-memory bytes.
        let mut queue: VecDeque<StoredFrontierRequest> =
            decode_with_request_shape::<_, Vec<ObjectShape<FrontierRequestShape>>>(
                bytes_for(LEGACY_QUEUE_FILE)?,
                "parse queue.json",
            )?;
        for request in &queue {
            load_request(request.clone())?;
        }

        let seen: Vec<String> = serde_json::from_slice(bytes_for(LEGACY_SEEN_FILE)?)
            .map_err(|e| KumoError::store("parse seen.json", e))?;
        let dead_letters: Vec<StoredDeadLetter> = match source_layout {
            LegacyLayout::PublishedV050TwoFile => Vec::new(),
            LegacyLayout::MainFourFile => {
                let stored_leases: Vec<StoredFrontierLease> =
                    decode_with_request_shape::<_, Vec<ObjectShape<LeaseOrDeadLetterShape>>>(
                        bytes_for(LEGACY_LEASES_FILE)?,
                        "parse leases.json",
                    )?;
                validate_stored_leases(&stored_leases)?;
                for lease in stored_leases.into_iter().rev() {
                    load_request(lease.request.clone())?;
                    queue.push_front(lease.request);
                }

                let dead_letters: Vec<StoredDeadLetter> =
                    decode_with_request_shape::<_, Vec<ObjectShape<LeaseOrDeadLetterShape>>>(
                        bytes_for(LEGACY_DEAD_LETTERS_FILE)?,
                        "parse dead_letters.json",
                    )?;
                validate_stored_dead_letters(&dead_letters)?;
                dead_letters
            }
        };

        let write_result = (|| -> Result<(), KumoError> {
            // Publish the reservation before the destination can look fresh.
            // create_dir still provides the final atomic no-overwrite check.
            reserve_migration_destination(&canon_dest)?;
            fs::create_dir(&canon_dest).map_err(|e| {
                KumoError::store(
                    format!("create destination directory {}", canon_dest.display()),
                    e,
                )
            })?;
            let mut lock = acquire_exclusive_lock(&canon_dest, true)?;
            // Keep a marker in the lock file so a destination with persistence
            // work begun and no manifest cannot be reopened as an empty frontier.
            lock.write_all(migration_marker_contents(&canon_dest)?.as_bytes())
                .and_then(|()| lock.sync_all())
                .map_err(|e| KumoError::store("record migration in frontier.lock", e))?;
            let mut cursor = CommitCursor {
                generation: 0,
                next_generation: 1,
            };
            cursor
                .commit(
                    &canon_dest,
                    FormatV2Snapshot {
                        format_version: FORMAT_VERSION,
                        generation: 1,
                        lease_count: 0,
                        queue: queue.into(),
                        leases: Vec::new(),
                        dead_letters,
                        seen,
                    },
                    FailedCommitArtifacts::Preserve,
                )
                .map_err(|commit_err| match commit_err {
                    CommitError::PreCommit(err) | CommitError::PostCommitSyncUncertain(err) => err,
                })?;
            sync_parent_dir(&canon_dest)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            return Err(KumoError::store(
                format!(
                    "offline migration failed at '{}'; keep the attempted destination offline for inspection and use a new path for any retry",
                    canon_dest.display()
                ),
                err,
            ));
        }

        Ok(())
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
    /// After a terminal persistence panic, counts are from before the failed
    /// operation. Use [Frontier::check_health] to distinguish that case.
    pub async fn state(&self) -> FileFrontierState {
        let state = self.state.lock().await;
        let (queued, seen) = self
            .storage
            .terminal_counts
            .get()
            .copied()
            .unwrap_or_else(|| (state.queue.len(), state.seen_exact.len()));
        FileFrontierState {
            dir: self.storage.dir.clone(),
            queued,
            seen,
            flush_every: self.flush_every,
        }
    }

    /// Flush current state to disk on the current Tokio runtime's blocking pool.
    ///
    /// A successful flush returns and consumes the prior latched error when its
    /// completion is observed. Dropping the future after submission can leave
    /// a committed snapshot and preserves any prior error.
    pub async fn flush(&self) -> Result<(), KumoError> {
        let state = Arc::clone(&self.state).lock_owned().await;
        let completion = self
            .submit(state, |mut transaction| {
                let pending_error = transaction.run(|state, storage| {
                    if let Err(
                        CommitError::PreCommit(err) | CommitError::PostCommitSyncUncertain(err),
                    ) = state.commit_snapshot(&storage.storage_dir)
                    {
                        storage.health_latch.latch_ref(&err);
                        return Err(err);
                    }
                    Ok(storage.health_latch.check().is_err())
                })?;
                Ok::<_, KumoError>(pending_error.then_some(transaction))
            })?
            .await
            .map_err(BlockingTransaction::join_error)?
            .ok_or_else(BlockingTransaction::terminal_error)??;

        // Consume under the same admission, in the poll observing completion.
        if let Some(transaction) = completion
            && let Some(error) = transaction.storage.health_latch.take_if_latched()
        {
            return Err(error);
        }
        Ok(())
    }

    async fn enqueue(
        &self,
        queued: FrontierRequest,
        deduplicate: bool,
        rollback_event: &'static str,
    ) -> bool {
        let mut state = Arc::clone(&self.state).lock_owned().await;
        if self.storage.check_terminal().is_err() {
            return false;
        }

        let dedup_key = if deduplicate {
            let key = queued.request().dedup_key().to_string();
            if state.seen_exact.contains(&key) {
                if !state.seen_bloom.check(&key) {
                    state.seen_bloom.set(&key);
                }
                return false;
            }
            Some(key)
        } else {
            None
        };

        let prev_push_count = state.push_count;
        let next_push_count = if self.flush_every == 0 {
            prev_push_count
        } else {
            prev_push_count.checked_add(1).unwrap_or(self.flush_every)
        };
        let should_flush = self.flush_every != 0 && next_push_count >= self.flush_every;
        let append = move |state: &mut FrontierState| {
            if let Some(key) = &dedup_key {
                state.seen_exact.insert(key.clone());
            }
            state.push_count = if should_flush { 0 } else { next_push_count };
            state.queue.push_back(queued);
            dedup_key
        };

        if !should_flush {
            if let Some(key) = append(&mut state) {
                state.seen_bloom.set(&key);
            }
            return true;
        }

        self.transact(state, move |state, storage| {
            let dedup_key = append(state);
            match state.commit_snapshot(&storage.storage_dir) {
                Ok(()) => {}
                Err(CommitError::PreCommit(err)) => {
                    state.queue.pop_back();
                    if let Some(key) = dedup_key {
                        state.seen_exact.remove(&key);
                    }
                    state.push_count = prev_push_count;
                    tracing::error!(
                        target: crate::logging::target::CRAWL,
                        event = rollback_event,
                        stage = "pre_commit_rollback",
                        dir = %storage.dir.display(),
                        error = %err,
                        "auto-flush failed before commit; rolled back enqueue and push counter"
                    );
                    storage.health_latch.latch_owned(err);
                    return false;
                }
                Err(CommitError::PostCommitSyncUncertain(err)) => {
                    storage.health_latch.latch_owned(err);
                }
            }
            if let Some(key) = dedup_key {
                state.seen_bloom.set(&key);
            }
            true
        })
        .await
        .unwrap_or(false)
    }

    fn submit<T: Send + 'static>(
        &self,
        state: OwnedMutexGuard<FrontierState>,
        run: impl FnOnce(BlockingTransaction) -> T + Send + 'static,
    ) -> Result<JoinHandle<Option<T>>, KumoError> {
        self.storage.check_terminal()?;
        let runtime = Handle::try_current().map_err(|source| {
            let error =
                KumoError::store("FileFrontier persistence requires a Tokio runtime", source);
            self.storage.health_latch.latch_ref(&error);
            error
        })?;

        // Tokio can panic while submitting after it has already queued the
        // closure (for example, if it cannot start a blocking thread). Hold
        // the transaction in a slot until submission returns. A queued discard
        // only drops the closure's Arc, even if it happens inside spawn_blocking.
        let slot = Arc::new(StdMutex::new(Some(BlockingTransaction {
            state,
            storage: Arc::clone(&self.storage),
            phase: BlockingPhase::Queued,
        })));
        let worker_slot = Arc::clone(&slot);
        let mut pending = slot.lock().unwrap_or_else(|error| error.into_inner());
        let task = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.spawn_blocking(move || {
                let transaction = worker_slot
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                transaction.map(run)
            })
        }));
        match task {
            Ok(task) => Ok(task),
            Err(_) => {
                if let Some(mut transaction) = pending.take() {
                    let _ = self.storage.terminal_counts.set((
                        transaction.state.queue.len(),
                        transaction.state.seen_exact.len(),
                    ));
                    transaction.phase = BlockingPhase::Finished;
                }
                Err(BlockingTransaction::terminal_error())
            }
        }
    }

    async fn transact<T: Send + 'static>(
        &self,
        state: OwnedMutexGuard<FrontierState>,
        operation: impl FnOnce(&mut FrontierState, &FileFrontierStorage) -> T + Send + 'static,
    ) -> Result<T, KumoError> {
        self.submit(state, move |mut transaction| transaction.run(operation))?
            .await
            .map_err(BlockingTransaction::join_error)?
            .ok_or_else(BlockingTransaction::terminal_error)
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
        let deduplicate = !request.dont_filter_enabled();
        self.enqueue(
            FrontierRequest::new(request, depth, 0),
            deduplicate,
            "frontier.file.push_pre_commit_rollback",
        )
        .await
    }

    async fn push_request_force(&self, queued: FrontierRequest) {
        self.enqueue(
            queued,
            false,
            "frontier.file.push_force_pre_commit_rollback",
        )
        .await;
    }

    async fn pop_request(&self) -> Option<FrontierRequest> {
        let mut state = self.state.lock().await;
        self.storage.check_terminal().ok()?;
        state.reclaim_expired_leases(SystemTime::now());
        state.queue.pop_front()
    }

    async fn lease_request(&self, ttl: Duration) -> Option<FrontierLease> {
        self.try_lease_request(ttl).await.ok().flatten()
    }

    async fn try_lease_request(&self, ttl: Duration) -> Result<Option<FrontierLease>, KumoError> {
        let state = Arc::clone(&self.state).lock_owned().await;
        self.storage.check_health()?;
        let now = SystemTime::now();
        if self.storage.lease_expiration(now, ttl).is_none()
            || (state.queue.is_empty() && !state.leases.iter().any(|lease| lease.is_expired(now)))
        {
            return Ok(None);
        }
        self.transact(state, move |state, storage| storage.lease(state, ttl))
            .await?
    }

    async fn check_health(&self) -> Result<(), KumoError> {
        self.storage.check_health()
    }

    async fn ack_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let state = Arc::clone(&self.state).lock_owned().await;
        let lease_id = lease_id.clone();
        self.transact(state, move |state, storage| {
            storage.ack_lease(state, &lease_id)
        })
        .await?
    }

    async fn release_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let state = Arc::clone(&self.state).lock_owned().await;
        let lease_id = lease_id.clone();
        self.transact(state, move |state, storage| {
            storage.release_lease(state, &lease_id)
        })
        .await?
    }

    async fn dead_letter(
        &self,
        lease_id: &FrontierLeaseId,
        reason: DeadLetterReason,
    ) -> Result<(), KumoError> {
        let state = Arc::clone(&self.state).lock_owned().await;
        let lease_id = lease_id.clone();
        self.transact(state, move |state, storage| {
            storage.dead_letter(state, &lease_id, reason)
        })
        .await?
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn len(&self) -> usize {
        let mut state = self.state.lock().await;
        if self.storage.check_terminal().is_err() {
            return 0;
        }
        state.reclaim_expired_leases(SystemTime::now());
        state.queue.len()
    }

    async fn flush(&self) -> Result<(), KumoError> {
        FileFrontier::flush(self).await
    }
}

impl FileFrontierStorage {
    fn lease_expiration(&self, now: SystemTime, ttl: Duration) -> Option<(u64, SystemTime)> {
        let expiration = compute_lease_expiration(now, ttl);
        if expiration.is_none() {
            tracing::warn!(
                target: crate::logging::target::CRAWL,
                event = "frontier.file.lease_ttl_invalid",
                dir = %self.dir.display(),
                ttl_secs = ttl.as_secs(),
                ttl_subsec_nanos = ttl.subsec_nanos(),
                "cannot lease request: lease expiration cannot be represented as a finite millisecond timestamp"
            );
        }
        expiration
    }

    fn lease(
        &self,
        state: &mut FrontierState,
        ttl: Duration,
    ) -> Result<Option<FrontierLease>, KumoError> {
        let now = SystemTime::now();
        let Some((expires_at_ms, expires_at)) = self.lease_expiration(now, ttl) else {
            return Ok(None);
        };

        let reclaimed = state.reclaim_expired_leases_reversible(now);

        let Some(request) = state.queue.pop_front() else {
            return Ok(None);
        };

        let prev_lease_count = state.lease_count;
        let id = match state.allocate_lease_id(now) {
            Ok(id) => id,
            Err(err) => {
                state.queue.push_front(request);
                state.rollback_reclaimed_leases(reclaimed);
                self.health_latch.latch_ref(&err);
                return Err(err);
            }
        };

        let active = ActiveLease::new(id, request, expires_at_ms, expires_at, 1);
        let lease = active.to_frontier_lease();
        state.leases.push(active);

        match state.commit_snapshot(&self.storage_dir) {
            Ok(()) => Ok(Some(lease)),
            Err(CommitError::PreCommit(err)) => {
                if let Some(active) = state.leases.pop() {
                    state.queue.push_front(active.request);
                }
                state.lease_count = prev_lease_count;
                state.rollback_reclaimed_leases(reclaimed);
                tracing::error!(
                    target: crate::logging::target::CRAWL,
                    event = "frontier.file.lease_pre_commit_rollback",
                    stage = "pre_commit_rollback",
                    dir = %self.dir.display(),
                    error = %err,
                    "lease commit failed before manifest switch; rolled back lease, queue, expired-lease reclaim, and lease counter"
                );
                self.health_latch.latch_ref(&err);
                Err(err)
            }
            Err(CommitError::PostCommitSyncUncertain(err)) => {
                // `manifest.json` already visibly records this lease; keep RAM
                // aligned with disk, never hand out the lease, and latch error.
                self.health_latch.latch_ref(&err);
                Err(err)
            }
        }
    }

    fn ack_lease(
        &self,
        state: &mut FrontierState,
        lease_id: &FrontierLeaseId,
    ) -> Result<(), KumoError> {
        let removed = state.remove_lease_with_index(lease_id);

        match state.commit_snapshot(&self.storage_dir) {
            Ok(()) => Ok(()),
            Err(CommitError::PreCommit(err)) => {
                if let Some((index, lease)) = removed {
                    let insert_at = index.min(state.leases.len());
                    state.leases.insert(insert_at, lease);
                }
                tracing::error!(
                    target: crate::logging::target::CRAWL,
                    event = "frontier.file.ack_pre_commit_rollback",
                    stage = "pre_commit_rollback",
                    dir = %self.dir.display(),
                    error = %err,
                    "ack_lease failed before commit; rolled back lease ownership state"
                );
                self.health_latch.latch_ref(&err);
                Err(err)
            }
            Err(CommitError::PostCommitSyncUncertain(err)) => {
                self.health_latch.latch_ref(&err);
                Err(err)
            }
        }
    }

    fn release_lease(
        &self,
        state: &mut FrontierState,
        lease_id: &FrontierLeaseId,
    ) -> Result<(), KumoError> {
        let removed_meta =
            if let Some((original_index, lease)) = state.remove_lease_with_index(lease_id) {
                state.queue.push_back(lease.request);
                Some(ReclaimedLeaseMeta {
                    original_index,
                    id: lease.id,
                    expires_at_ms: lease.expires_at_ms,
                    expires_at: lease.expires_at,
                    delivery_count: lease.delivery_count,
                })
            } else {
                None
            };

        match state.commit_snapshot(&self.storage_dir) {
            Ok(()) => Ok(()),
            Err(CommitError::PreCommit(err)) => {
                if let Some(meta) = removed_meta
                    && let Some(request) = state.queue.pop_back()
                {
                    let insert_at = meta.original_index.min(state.leases.len());
                    state.leases.insert(
                        insert_at,
                        ActiveLease::new(
                            meta.id,
                            request,
                            meta.expires_at_ms,
                            meta.expires_at,
                            meta.delivery_count,
                        ),
                    );
                }
                tracing::error!(
                    target: crate::logging::target::CRAWL,
                    event = "frontier.file.release_pre_commit_rollback",
                    stage = "pre_commit_rollback",
                    dir = %self.dir.display(),
                    error = %err,
                    "release_lease failed before commit; rolled back queue and lease ownership state"
                );
                self.health_latch.latch_ref(&err);
                Err(err)
            }
            Err(CommitError::PostCommitSyncUncertain(err)) => {
                self.health_latch.latch_ref(&err);
                Err(err)
            }
        }
    }

    fn dead_letter(
        &self,
        state: &mut FrontierState,
        lease_id: &FrontierLeaseId,
        reason: DeadLetterReason,
    ) -> Result<(), KumoError> {
        let removed = if let Some((index, lease)) = state.remove_lease_with_index(lease_id) {
            state.dead_letters.push(StoredDeadLetter {
                id: lease.id.to_string(),
                request: StoredFrontierRequest::from(&lease.request),
                reason: reason.as_str().to_string(),
                delivery_count: lease.delivery_count,
                dead_lettered_at_ms: system_time_to_ms(SystemTime::now()),
            });
            Some((index, lease))
        } else {
            None
        };

        match state.commit_snapshot(&self.storage_dir) {
            Ok(()) => Ok(()),
            Err(CommitError::PreCommit(err)) => {
                if let Some((index, lease)) = removed {
                    state.dead_letters.pop();
                    let insert_at = index.min(state.leases.len());
                    state.leases.insert(insert_at, lease);
                }
                tracing::error!(
                    target: crate::logging::target::CRAWL,
                    event = "frontier.file.dead_letter_pre_commit_rollback",
                    stage = "pre_commit_rollback",
                    dir = %self.dir.display(),
                    error = %err,
                    "dead_letter failed before commit; rolled back dead-letter and lease ownership state"
                );
                self.health_latch.latch_ref(&err);
                Err(err)
            }
            Err(CommitError::PostCommitSyncUncertain(err)) => {
                self.health_latch.latch_ref(&err);
                Err(err)
            }
        }
    }
}
