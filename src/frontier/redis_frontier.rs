use std::{
    sync::{
        LazyLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rand::Rng;
use redis::{AsyncCommands, Client};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    error::KumoError,
    request::{CrawlRequest, FrontierRequest, StoredFrontierRequest},
};

use super::{DeadLetterReason, Frontier, FrontierLease, FrontierLeaseId, HealthLatch};

const REDIS_BATCH_LIMIT: usize = 128;

// Atomically deduplicate and enqueue a pre-serialized ready member.
//
// Redis Lua scripts provide single-threaded isolation, not automatic rollback
// after runtime errors. To preserve the invariant that a failed enqueue never
// leaves a newly inserted `seen_key` marker without queued work:
// 1. Validate all arguments and key types via `redis.pcall('TYPE', ...)` and
//    check `redis.pcall('SISMEMBER', ...)` before any mutation.
// 2. Insert into `ready_key` first using `ZADD ... NX` and verify the reply is
//    explicitly `1` (newly inserted) before touching `seen_key` or compensating.
//    If `ZADD ... NX` returns `0`, never run `SADD` or compensating `ZREM`.
// 3. Wrap `SADD` in `redis.pcall`. If `SADD` fails, run compensating
//    `redis.pcall('ZREM', KEYS[2], member)` and inspect its result:
//    - `1` -> `REJECTED_COMPENSATED` (confirmed rejection after cleanup)
//    - error table -> `PARTIAL_WRITE` (queued member left without seen marker)
//    - any other reply -> `PARTIAL_OR_UNKNOWN` (unverified cleanup state)
const ENQUEUE_SCRIPT: &str = r#"
local dont_filter = ARGV[1]
if dont_filter ~= '0' and dont_filter ~= '1' then
  return { 'REJECTED_PRE_MUTATION', 'ERR invalid dont_filter flag' }
end

local score = tonumber(ARGV[3])
if not score or score ~= score or score == math.huge or score == -math.huge then
  return { 'REJECTED_PRE_MUTATION', 'ERR invalid priority score' }
end

local member = ARGV[4]
if not member or member == '' then
  return { 'REJECTED_PRE_MUTATION', 'ERR empty ready member' }
end

local ready_type_res = redis.pcall('TYPE', KEYS[2])
if type(ready_type_res) == 'table' and ready_type_res.err then
  return { 'REJECTED_PRE_MUTATION', tostring(ready_type_res.err) }
end
local ready_type = type(ready_type_res) == 'table' and ready_type_res.ok or nil
if ready_type ~= 'none' and ready_type ~= 'zset' then
  return { 'REJECTED_PRE_MUTATION', 'WRONGTYPE ready_key is ' .. tostring(ready_type) }
end

if dont_filter == '0' then
  if KEYS[1] == KEYS[2] then
    return { 'REJECTED_PRE_MUTATION', 'ERR seen_key and ready_key must be distinct' }
  end

  local seen_type_res = redis.pcall('TYPE', KEYS[1])
  if type(seen_type_res) == 'table' and seen_type_res.err then
    return { 'REJECTED_PRE_MUTATION', tostring(seen_type_res.err) }
  end
  local seen_type = type(seen_type_res) == 'table' and seen_type_res.ok or nil
  if seen_type ~= 'none' and seen_type ~= 'set' then
    return { 'REJECTED_PRE_MUTATION', 'WRONGTYPE seen_key is ' .. tostring(seen_type) }
  end

  local is_member_res = redis.pcall('SISMEMBER', KEYS[1], ARGV[2])
  if type(is_member_res) == 'table' and is_member_res.err then
    return { 'REJECTED_PRE_MUTATION', tostring(is_member_res.err) }
  end
  if is_member_res == 1 then
    return { 'DUPLICATE', '' }
  end
  if is_member_res ~= 0 then
    return { 'REJECTED_PRE_MUTATION', 'ERR unexpected SISMEMBER reply: ' .. tostring(is_member_res) }
  end
end

local zadd_res = redis.pcall('ZADD', KEYS[2], 'NX', ARGV[3], member)
if type(zadd_res) == 'table' and zadd_res.err then
  return { 'REJECTED_PRE_MUTATION', tostring(zadd_res.err) }
end
if zadd_res == 0 then
  return { 'REJECTED_PRE_MUTATION', 'ERR ready member already exists' }
end
if zadd_res ~= 1 then
  return { 'PARTIAL_OR_UNKNOWN', 'unexpected ZADD NX reply: ' .. tostring(zadd_res) }
end

if dont_filter == '0' then
  local sadd_res = redis.pcall('SADD', KEYS[1], ARGV[2])
  if type(sadd_res) == 'table' and sadd_res.err then
    local zrem_res = redis.pcall('ZREM', KEYS[2], member)
    if type(zrem_res) == 'table' and zrem_res.err then
      return {
        'PARTIAL_WRITE',
        'SADD failed (' .. tostring(sadd_res.err) .. '); compensating ZREM failed (' .. tostring(zrem_res.err) .. ')'
      }
    elseif zrem_res == 1 then
      return { 'REJECTED_COMPENSATED', tostring(sadd_res.err) }
    else
      return {
        'PARTIAL_OR_UNKNOWN',
        'SADD failed (' .. tostring(sadd_res.err) .. '); compensating ZREM returned unexpected reply (' .. tostring(zrem_res) .. ')'
      }
    end
  end
  if sadd_res ~= 1 then
    return {
      'PARTIAL_OR_UNKNOWN',
      'ZADD NX inserted ready member but SADD returned unexpected reply (' .. tostring(sadd_res) .. ')'
    }
  end
end

return { 'ENQUEUED', '' }
"#;

const LEASE_SCRIPT: &str = r#"
local members = redis.call('ZRANGE', KEYS[1], 0, 0)
if #members == 0 then
  return nil
end

local member = members[1]
redis.call('ZREM', KEYS[1], member)
local decoded = cjson.decode(member)
local raw = decoded.request
local delivery = redis.call('HINCRBY', KEYS[4], raw, 1)
local lease = cjson.encode({ request = raw, delivery_count = delivery })
redis.call('HSET', KEYS[2], ARGV[1], lease)
redis.call('ZADD', KEYS[3], ARGV[2], ARGV[1])
return { raw, delivery }
"#;

const ACK_SCRIPT: &str = r#"
local lease = redis.call('HGET', KEYS[1], ARGV[1])
if lease then
  local decoded = cjson.decode(lease)
  redis.call('HDEL', KEYS[3], decoded.request)
end
redis.call('HDEL', KEYS[1], ARGV[1])
redis.call('ZREM', KEYS[2], ARGV[1])
return 1
"#;

const RELEASE_SCRIPT: &str = r#"
local lease = redis.call('HGET', KEYS[1], ARGV[1])
if not lease then
  redis.call('ZREM', KEYS[2], ARGV[1])
  return 0
end

local decoded = cjson.decode(lease)
redis.call('HDEL', KEYS[1], ARGV[1])
redis.call('ZREM', KEYS[2], ARGV[1])
redis.call('ZADD', KEYS[3], ARGV[2], ARGV[3])
return 1
"#;

const DEAD_LETTER_SCRIPT: &str = r#"
local lease = redis.call('HGET', KEYS[1], ARGV[1])
if not lease then
  redis.call('ZREM', KEYS[2], ARGV[1])
  return 0
end

local decoded = cjson.decode(lease)
redis.call('HDEL', KEYS[1], ARGV[1])
redis.call('ZREM', KEYS[2], ARGV[1])
redis.call('HDEL', KEYS[4], decoded.request)
redis.call('RPUSH', KEYS[3], cjson.encode({
  id = ARGV[1],
  request = decoded.request,
  reason = ARGV[2],
  delivery_count = decoded.delivery_count,
  dead_lettered_at_ms = ARGV[3]
}))
return 1
"#;

const RECLAIM_LEASES_SCRIPT: &str = r#"
local ids = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', ARGV[1], 'LIMIT', 0, ARGV[2])
local reclaimed = 0
for _, id in ipairs(ids) do
  local lease = redis.call('HGET', KEYS[1], id)
  if lease then
    local decoded = cjson.decode(lease)
    local request = cjson.decode(decoded.request)
    local priority = request.request.priority or 0
    local member = cjson.encode({ id = ARGV[3] .. '-' .. reclaimed, request = decoded.request })
    redis.call('ZADD', KEYS[3], -priority, member)
    redis.call('HDEL', KEYS[1], id)
    reclaimed = reclaimed + 1
  end
  redis.call('ZREM', KEYS[2], id)
end
return reclaimed
"#;

const PROMOTE_DELAYED_SCRIPT: &str = r#"
local members = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, ARGV[2])
local promoted = 0
for _, member in ipairs(members) do
  if redis.call('ZREM', KEYS[1], member) == 1 then
    local decoded = cjson.decode(member)
    redis.call('ZADD', KEYS[2], decoded.priority_score, decoded.ready_member)
    promoted = promoted + 1
  end
end
return promoted
"#;

const MIGRATE_LEGACY_QUEUE_SCRIPT: &str = r#"
if redis.call('TYPE', KEYS[1]).ok ~= 'list' then
  return 0
end

local migrated = 0
for _ = 1, tonumber(ARGV[1]) do
  local raw = redis.call('LPOP', KEYS[1])
  if not raw then
    return migrated
  end

  local decoded = cjson.decode(raw)
  local priority = decoded.request.priority or 0
  local member = cjson.encode({ id = ARGV[2] .. '-' .. migrated, request = raw })
  redis.call('ZADD', KEYS[2], -priority, member)
  migrated = migrated + 1
end
return migrated
"#;

const POP_READY_SCRIPT: &str = r#"
local members = redis.call('ZRANGE', KEYS[1], 0, 0)
if #members == 0 then
  return nil
end
local member = members[1]
redis.call('ZREM', KEYS[1], member)
return member
"#;

// Pre-compute and cache SHA1 script handles once per process so steady-state
// calls send `EVALSHA` digests rather than full Lua source bodies.
static ENQUEUE_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(ENQUEUE_SCRIPT));
static LEASE_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(LEASE_SCRIPT));
static ACK_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(ACK_SCRIPT));
static RELEASE_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(RELEASE_SCRIPT));
static DEAD_LETTER_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(DEAD_LETTER_SCRIPT));
static RECLAIM_LEASES_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(RECLAIM_LEASES_SCRIPT));
static PROMOTE_DELAYED_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(PROMOTE_DELAYED_SCRIPT));
static MIGRATE_LEGACY_QUEUE_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(MIGRATE_LEGACY_QUEUE_SCRIPT));
static POP_READY_SCRIPT_CACHED: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(POP_READY_SCRIPT));

enum ScriptExecError {
    /// Failure returned by `EVALSHA` (either the initial call or the single
    /// call after `SCRIPT LOAD`).
    EvalSha(redis::RedisError),
    /// Failure returned by `SCRIPT LOAD` after a confirmed `NOSCRIPT` reply;
    /// the script body never executed on Redis.
    ScriptLoad(redis::RedisError),
}

impl ScriptExecError {
    fn into_redis_error(self) -> redis::RedisError {
        match self {
            Self::EvalSha(err) | Self::ScriptLoad(err) => err,
        }
    }
}

fn is_noscript_error(err: &redis::RedisError) -> bool {
    err.kind() == redis::ErrorKind::Server(redis::ServerErrorKind::NoScript)
}

/// Execute a cached Lua script via `EVALSHA`, loading it once via `SCRIPT LOAD`
/// only when Redis explicitly rejects the digest with `NOSCRIPT`.
///
/// Transport/I/O, timeout, dropped-connection, parse, and non-`NOSCRIPT` server
/// errors are returned immediately without retrying.
async fn eval_cached_script<T: redis::FromRedisValue>(
    script: &redis::Script,
    conn: &mut redis::aio::MultiplexedConnection,
    keys: &[&str],
    configure_args: impl FnOnce(&mut redis::Cmd),
) -> Result<T, ScriptExecError> {
    let mut eval_cmd = redis::cmd("EVALSHA");
    eval_cmd.arg(script.get_hash()).arg(keys.len());
    for key in keys {
        eval_cmd.arg(*key);
    }
    configure_args(&mut eval_cmd);

    match eval_cmd.query_async(conn).await {
        Ok(val) => Ok(val),
        Err(err) if is_noscript_error(&err) => {
            script
                .load_async(conn)
                .await
                .map_err(ScriptExecError::ScriptLoad)?;
            eval_cmd
                .query_async(conn)
                .await
                .map_err(ScriptExecError::EvalSha)
        }
        Err(err) => Err(ScriptExecError::EvalSha(err)),
    }
}

fn system_time_to_ms(time: SystemTime) -> Option<u64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(duration.as_millis()).ok()
}

fn now_ms() -> u64 {
    system_time_to_ms(SystemTime::now()).unwrap_or(0)
}

fn system_time_from_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn generate_worker_id() -> String {
    format!("{:032x}", rand::rng().random::<u128>())
}

fn redacted_url_target(raw_url: &str) -> String {
    match url::Url::parse(raw_url) {
        Ok(parsed) => {
            let scheme = parsed.scheme();
            match (parsed.host_str(), parsed.port()) {
                (Some(host), Some(port)) => format!("{scheme}://{host}:{port}"),
                (Some(host), None) => format!("{scheme}://{host}"),
                (None, _) => format!("{scheme}://<no-host>"),
            }
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnqueueFailureClass {
    /// Failed locally or rejected by Redis before any key mutation occurred.
    ConfirmedPreMutation,
    /// `SADD` failed after `ZADD NX` inserted the ready member, and
    /// compensating `ZREM` confirmed removal of that newly inserted member.
    ConfirmedCompensated,
    /// Transport I/O error, timeout, or connection drop/refusal occurred at
    /// the command-attempt boundary; command dispatch or execution on Redis
    /// cannot be ruled out.
    AmbiguousNetwork,
    /// `SADD` failed after `ZADD NX` inserted the ready member and
    /// compensating `ZREM` also failed; a queued member remains without a
    /// corresponding `seen_key` marker.
    KnownPartialWrite,
    /// Post-dispatch response was malformed, unexpected, or returned an
    /// unverified write/compensation state; cannot be assumed non-mutating.
    PossiblePartialWrite,
}

impl EnqueueFailureClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedPreMutation => "confirmed_pre_mutation_rejection",
            Self::ConfirmedCompensated => "confirmed_compensated_rejection",
            Self::AmbiguousNetwork => "ambiguous_network_outcome",
            Self::KnownPartialWrite => "known_partial_write",
            Self::PossiblePartialWrite => "possible_partial_write",
        }
    }
}

fn is_confirmed_pre_execution_server_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "NOPERM"
                | "NOAUTH"
                | "WRONGPASS"
                | "READONLY"
                | "LOADING"
                | "OOM"
                | "CROSSSLOT"
                | "CLUSTERDOWN"
                | "MASTERDOWN"
                | "TRYAGAIN"
                | "MOVED"
                | "ASK"
                | "BUSY"
                | "NOSCRIPT"
                | "WRONGTYPE"
        )
    )
}

fn classify_redis_write_error(err: &redis::RedisError, is_lua_script: bool) -> EnqueueFailureClass {
    match err.kind() {
        redis::ErrorKind::InvalidClientConfig
        | redis::ErrorKind::AuthenticationFailed
        | redis::ErrorKind::Client
        | redis::ErrorKind::MasterNameNotFoundBySentinel
        | redis::ErrorKind::NoValidReplicasFoundBySentinel
        | redis::ErrorKind::EmptySentinelList
        | redis::ErrorKind::ClusterConnectionNotFound
        | redis::ErrorKind::RESP3NotSupported => EnqueueFailureClass::ConfirmedPreMutation,
        redis::ErrorKind::Io => EnqueueFailureClass::AmbiguousNetwork,
        redis::ErrorKind::Server(_) => {
            if !is_lua_script || is_confirmed_pre_execution_server_code(err.code()) {
                EnqueueFailureClass::ConfirmedPreMutation
            } else {
                EnqueueFailureClass::PossiblePartialWrite
            }
        }
        redis::ErrorKind::Parse
        | redis::ErrorKind::UnexpectedReturnType
        | redis::ErrorKind::Extension => EnqueueFailureClass::PossiblePartialWrite,
        _ => {
            if err.is_io_error()
                || err.is_timeout()
                || err.is_connection_dropped()
                || err.is_connection_refusal()
            {
                EnqueueFailureClass::AmbiguousNetwork
            } else {
                EnqueueFailureClass::PossiblePartialWrite
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RedisDelayedRequest {
    id: String,
    request: String,
    priority_score: i32,
    ready_member: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RedisReadyRequest {
    id: String,
    request: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RedisLeaseValue {
    request: String,
    delivery_count: u32,
}

/// Frontier backed by Redis for multi-process distributed crawling.
///
/// The public constructor keeps the simple queue/seen key API. Kumo derives
/// related keys from `queue_key` for delayed requests, in-progress leases,
/// lease deadlines, delivery counts, and dead letters.
///
/// Each `RedisFrontier` instance generates a random 128-bit worker identity
/// included in ready, delayed, lease, reclaim, and legacy-migration IDs to
/// prevent collisions across concurrent workers and processes.
///
/// Deduplicated enqueues (`push` / `push_request`) execute atomically via a
/// Lua script that validates key types before mutation, inserts into
/// `ready_key` with `ZADD ... NX` first, and writes `seen_key` only after
/// confirming the member was newly inserted. If `SADD` fails, a compensating
/// `ZREM` removes only the newly inserted member and reports whether cleanup
/// succeeded or left a partial write.
///
/// # Deployment Assumptions & Semantics
///
/// - **No eviction:** Redis must be configured with `noeviction`; evicting
///   `seen_key`, `ready_key`, `delayed_key`, or lease keys invalidates
///   deduplication and durability invariants.
/// - **No external key mutation:** External clients must not mutate or
///   overwrite `queue_key`, `seen_key`, or derived frontier keys concurrently.
/// - **Redis compatibility & key locality:** Requires Redis `>= 3.0.2` (for
///   `ZADD ... NX` and Lua scripting). In Redis Cluster deployments, `seen_key`
///   and `queue_key` (with its derived keys) must share a hash slot (for
///   example via a common `{tag}`).
/// - **ACL permissions:** Credentials must permit `EVALSHA`, `SCRIPT LOAD`
///   (on script-cache miss), `TYPE`, `SISMEMBER`, `ZADD`, `ZREM`, and `SADD`
///   (plus lease/queue commands) on all frontier keys; denying `ZREM` while
///   allowing `ZADD` produces partial writes on `SADD` failure. Existing
///   `EVAL`-only ACLs are not compatible without granting `EVALSHA` and
///   `SCRIPT LOAD` (pending explicit owner approval for the `0.6.0` boundary).
/// - **Script caching (`EVALSHA`):** Scripts are hashed once per process with
///   [`redis::Script`] (`LazyLock`) and invoked via `EVALSHA`. Only an explicit
///   server `NOSCRIPT` rejection triggers `SCRIPT LOAD` followed by a single
///   `EVALSHA` retry; ambiguous I/O, timeout, connection drop, `NOPERM`, or
///   other non-`NOSCRIPT` server errors never trigger a retry or `EVAL` fallback.
///   Because `SCRIPT LOAD` only registers script source without executing it,
///   any `SCRIPT LOAD` failure (I/O, timeout, parse, unexpected response, or
///   server error) leaves script-cache population status unknown while
///   confirming frontier keys were not mutated (`ConfirmedPreMutation`), and
///   still invalidates the connection generation on transport/unrecoverable
///   errors. Concurrent cold-cache callers may issue idempotent `SCRIPT LOAD`
///   commands. If Redis evicts scripts, flushes its script cache
///   (`SCRIPT FLUSH`), restarts, or fails over to a replica without preloaded
///   scripts, the next `EVALSHA` recovers via `NOSCRIPT`; multi-node proxies
///   that do not share or broadcast script loads across shards may still return
///   a second `NOSCRIPT`, which fails closed.
/// - **Mixed legacy workers:** Existing persisted Redis records remain
///   readable without schema migration, but legacy workers without `worker_id`
///   or atomic enqueue remain subject to ID collisions and split-write races
///   until all workers are upgraded.
/// - **Delivery guarantees:** Kumo does **not** guarantee distributed
///   exactly-once delivery; ambiguous network failures, failed compensation,
///   lease expiry, and `push_force` retries yield at-least-once behavior on
///   healthy Redis and may drop or duplicate work under severe outages.
///
/// # Connection Reuse & Reconnect Semantics
///
/// `RedisFrontier` reuses a persistent [`redis::aio::MultiplexedConnection`]
/// rather than opening a fresh TCP/TLS connection per operation:
///
/// - **Initial validation & reuse:** [`RedisFrontier::new`] opens one
///   multiplexed connection, validates it with `PING`, and stores that
///   validated handle for immediate reuse across subsequent operations.
/// - **Concurrent multiplexing:** Callers clone the cached handle under a
///   short synchronous read lock (never held across `.await`) and execute
///   commands concurrently over the shared multiplexed transport without
///   serializing Redis operations under a global mutex.
/// - **Safe generation-gated reconnect:** When a command fails with a
///   transport/I/O, timeout, parse, authentication, or unrecoverable
///   connection error, only the matching connection generation is invalidated.
///   Subsequent operations coalesce onto a single `PING`-validated reconnect
///   attempt instead of spawning parallel handshakes.
/// - **No blind write replay & command-attempt boundary:** Pre-attempt
///   connection acquisition or reconnect failures occur before any command is
///   submitted and are classified as `ConfirmedPreMutation` for writes. Once a
///   command attempt begins on the multiplexed connection, an error does not
///   prove whether bytes were dispatched or whether Redis mutated state;
///   transport I/O, timeout, and connection drop/refusal errors at the
///   command-attempt boundary are conservatively classified as
///   `AmbiguousNetwork`, are never replayed automatically, and are never
///   reclassified as `ConfirmedPreMutation`. Only explicit server-proven
///   rejections (`ConfirmedPreMutation` pre-execution errors or
///   `ConfirmedCompensated`) rule out remote mutation.
/// - **Limitations:** Under default RESP2 connections, an idle socket closed
///   by Redis (`timeout`) is detected on the next dispatched command rather
///   than proactively. Multi-step operations (`prepare_ready_queue` +
///   `try_lease_request`/`pop_request`, `lease_payload` + `release_lease`,
///   `len`) do not span connections or roll back earlier steps on mid-sequence
///   drops. When Redis or serialization fails on non-`Result` methods (`push`,
///   `push_request`, `push_force`, `push_request_force`, `pop`, `pop_request`,
///   `lease_request`, `len`, `next_ready_delay`), `RedisFrontier` latches the
///   first error in memory and surfaces it via [`Frontier::check_health`] and
///   [`Frontier::flush`] without proactive Redis probes; recovery requires
///   creating a fresh [`RedisFrontier`] instance via [`RedisFrontier::new`].
///   Kumo does not guarantee exactly-once or unconditional at-least-once
///   delivery.
///
/// # Error-Reporting Limitations
///
/// Because [`Frontier::push`] and [`Frontier::push_request`] return `bool`,
/// callers cannot distinguish a duplicate rejection from a failure by the
/// return value alone without calling [`Frontier::check_health`]; all
/// non-confirmed outcomes return `false`, log structured diagnostics, and
/// latch non-duplicate failures in memory. Similarly, [`Frontier::push_force`]
/// and [`Frontier::push_request_force`] return `()`, log classified failures,
/// and latch them for [`Frontier::check_health`]. Use
/// [`Frontier::try_lease_request`] and [`Frontier::check_health`] to propagate
/// backend failures instead of collapsing them.
///
/// Supports both standard Redis (`redis://`) and TLS connections (`rediss://`).
///
/// # Example
/// ```rust,ignore
/// let frontier = RedisFrontier::new(
///     "rediss://default:token@host:6379",
///     "kumo:queue",
///     "kumo:seen",
/// ).await?;
///
/// CrawlEngine::builder()
///     .frontier(frontier)
///     .run(MySpider)
///     .await?;
/// ```
pub struct RedisFrontier {
    connections: ConnectionCache,
    queue_key: String,
    ready_key: String,
    seen_key: String,
    delayed_key: String,
    leases_key: String,
    lease_deadlines_key: String,
    delivery_counts_key: String,
    dead_letters_key: String,
    worker_id: String,
    sequence: AtomicU64,
    health_latch: HealthLatch,
}

#[derive(Clone)]
struct CachedConnection {
    generation: u64,
    conn: redis::aio::MultiplexedConnection,
}

impl CachedConnection {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn conn_mut(&mut self) -> &mut redis::aio::MultiplexedConnection {
        &mut self.conn
    }
}

type ReconnectOutcome = Option<Result<CachedConnection, (&'static str, redis::RedisError)>>;

enum SlotState {
    Connected(CachedConnection),
    Disconnected,
    Connecting {
        attempt_id: u64,
        rx: watch::Receiver<ReconnectOutcome>,
    },
}

struct ConnectionCacheInner {
    next_generation: u64,
    next_attempt_id: u64,
    state: SlotState,
}

struct ConnectionCache {
    client: Client,
    inner: RwLock<ConnectionCacheInner>,
}

struct ReconnectGuard<'a> {
    inner: &'a RwLock<ConnectionCacheInner>,
    attempt_id: u64,
    completed: bool,
}

impl Drop for ReconnectGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let SlotState::Connecting { attempt_id, .. } = guard.state
            && attempt_id == self.attempt_id
        {
            guard.state = SlotState::Disconnected;
        }
    }
}

fn should_invalidate_connection(err: &redis::RedisError) -> bool {
    err.is_unrecoverable_error() || err.is_io_error()
}

enum AcquireStep {
    Ready(CachedConnection),
    Wait(watch::Receiver<ReconnectOutcome>),
    Disconnected,
}

impl ConnectionCache {
    fn new(client: Client, initial_conn: redis::aio::MultiplexedConnection) -> Self {
        Self {
            client,
            inner: RwLock::new(ConnectionCacheInner {
                next_generation: 1,
                next_attempt_id: 0,
                state: SlotState::Connected(CachedConnection {
                    generation: 0,
                    conn: initial_conn,
                }),
            }),
        }
    }

    fn inspect_state(state: &SlotState) -> AcquireStep {
        match state {
            SlotState::Connected(cached) => AcquireStep::Ready(cached.clone()),
            SlotState::Connecting { rx, .. } => AcquireStep::Wait(rx.clone()),
            SlotState::Disconnected => AcquireStep::Disconnected,
        }
    }

    async fn connect_and_ping(
        client: &Client,
    ) -> Result<redis::aio::MultiplexedConnection, (&'static str, redis::RedisError)> {
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| ("redis get connection", e))?;
        let _pong: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(|e| ("redis ping", e))?;
        Ok(conn)
    }

    async fn wait_for_reconnect(
        mut rx: watch::Receiver<ReconnectOutcome>,
    ) -> Result<CachedConnection, KumoError> {
        loop {
            if let Some(outcome) = rx.borrow_and_update().clone() {
                return outcome.map_err(|(ctx, err)| KumoError::store(ctx, err));
            }
            if rx.changed().await.is_err() {
                return Err(KumoError::store_msg(
                    "redis connection attempt cancelled before completion",
                ));
            }
        }
    }

    async fn acquire(&self) -> Result<CachedConnection, KumoError> {
        let fast_step = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            Self::inspect_state(&guard.state)
        };
        match fast_step {
            AcquireStep::Ready(cached) => return Ok(cached),
            AcquireStep::Wait(rx) => return Self::wait_for_reconnect(rx).await,
            AcquireStep::Disconnected => {}
        }

        enum WriteStep {
            Ready(CachedConnection),
            Wait(watch::Receiver<ReconnectOutcome>),
            Lead {
                attempt_id: u64,
                tx: watch::Sender<ReconnectOutcome>,
            },
        }

        let write_step = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            match Self::inspect_state(&guard.state) {
                AcquireStep::Ready(cached) => WriteStep::Ready(cached),
                AcquireStep::Wait(rx) => WriteStep::Wait(rx),
                AcquireStep::Disconnected => {
                    let attempt_id = guard.next_attempt_id;
                    guard.next_attempt_id = guard.next_attempt_id.wrapping_add(1);
                    let (tx, rx) = watch::channel(None);
                    guard.state = SlotState::Connecting { attempt_id, rx };
                    WriteStep::Lead { attempt_id, tx }
                }
            }
        };

        let (attempt_id, tx) = match write_step {
            WriteStep::Ready(cached) => return Ok(cached),
            WriteStep::Wait(rx) => return Self::wait_for_reconnect(rx).await,
            WriteStep::Lead { attempt_id, tx } => (attempt_id, tx),
        };

        let mut drop_guard = ReconnectGuard {
            inner: &self.inner,
            attempt_id,
            completed: false,
        };

        match Self::connect_and_ping(&self.client).await {
            Ok(conn) => {
                let cached = {
                    let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
                    let generation = guard.next_generation;
                    guard.next_generation = guard.next_generation.wrapping_add(1);
                    let cached = CachedConnection { generation, conn };
                    guard.state = SlotState::Connected(cached.clone());
                    drop_guard.completed = true;
                    cached
                };
                let _ = tx.send(Some(Ok(cached.clone())));
                Ok(cached)
            }
            Err((context, err)) => {
                {
                    let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
                    if let SlotState::Connecting {
                        attempt_id: cur_id, ..
                    } = guard.state
                        && cur_id == attempt_id
                    {
                        guard.state = SlotState::Disconnected;
                    }
                    drop_guard.completed = true;
                }
                let _ = tx.send(Some(Err((context, err.clone()))));
                Err(KumoError::store(context, err))
            }
        }
    }

    fn handle_error(&self, generation: u64, err: &redis::RedisError) {
        if !should_invalidate_connection(err) {
            return;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let SlotState::Connected(active) = &guard.state
            && active.generation == generation
        {
            guard.state = SlotState::Disconnected;
        }
    }
}

impl RedisFrontier {
    /// Connect to Redis and verify the connection with a PING.
    pub async fn new(
        url: &str,
        queue_key: impl Into<String>,
        seen_key: impl Into<String>,
    ) -> Result<Self, KumoError> {
        let client = Client::open(url).map_err(|e| KumoError::store("redis connect", e))?;
        let conn = ConnectionCache::connect_and_ping(&client)
            .await
            .map_err(|(ctx, e)| KumoError::store(ctx, e))?;

        let queue_key = queue_key.into();
        Ok(Self {
            connections: ConnectionCache::new(client, conn),
            delayed_key: format!("{queue_key}:delayed"),
            ready_key: format!("{queue_key}:ready"),
            leases_key: format!("{queue_key}:leases"),
            lease_deadlines_key: format!("{queue_key}:lease_deadlines"),
            delivery_counts_key: format!("{queue_key}:delivery_counts"),
            dead_letters_key: format!("{queue_key}:dead_letters"),
            queue_key,
            seen_key: seen_key.into(),
            worker_id: generate_worker_id(),
            sequence: AtomicU64::new(0),
            health_latch: HealthLatch::new(),
        })
    }

    /// Delete all Redis keys owned by this frontier to start a fresh crawl.
    pub async fn clear(&self) -> Result<(), KumoError> {
        let mut leased = self.conn().await?;
        let generation = leased.generation();
        redis::pipe()
            .del(&self.queue_key)
            .del(&self.ready_key)
            .del(&self.seen_key)
            .del(&self.delayed_key)
            .del(&self.leases_key)
            .del(&self.lease_deadlines_key)
            .del(&self.delivery_counts_key)
            .del(&self.dead_letters_key)
            .query_async::<()>(leased.conn_mut())
            .await
            .map_err(|e| self.map_redis_error(generation, "redis clear", e))
    }

    async fn conn(&self) -> Result<CachedConnection, KumoError> {
        match self.connections.acquire().await {
            Ok(conn) => Ok(conn),
            Err(err) => {
                self.health_latch
                    .latch_owned(Self::sanitize_store_error(&err));
                Err(err)
            }
        }
    }

    fn trusted_redis_code(err: &redis::RedisError) -> &'static str {
        match err.kind() {
            redis::ErrorKind::Server(_) | redis::ErrorKind::Extension => match err.code() {
                Some("ERR") => "ERR",
                Some("EXECABORT") => "EXECABORT",
                Some("LOADING") => "LOADING",
                Some("NOSCRIPT") => "NOSCRIPT",
                Some("MOVED") => "MOVED",
                Some("ASK") => "ASK",
                Some("TRYAGAIN") => "TRYAGAIN",
                Some("CLUSTERDOWN") => "CLUSTERDOWN",
                Some("CROSSSLOT") => "CROSSSLOT",
                Some("MASTERDOWN") => "MASTERDOWN",
                Some("READONLY") => "READONLY",
                Some("NOTBUSY") => "NOTBUSY",
                Some("WRONGTYPE") => "WRONGTYPE",
                Some("NOPERM") => "NOPERM",
                Some("NOAUTH") => "NOAUTH",
                Some("WRONGPASS") => "WRONGPASS",
                Some("OOM") => "OOM",
                Some("BUSY") => "BUSY",
                Some(_) => "UNKNOWN_EXTENSION",
                None => "none",
            },
            _ => "none",
        }
    }

    fn sanitized_redis_error(
        context: &str,
        err: &redis::RedisError,
        outcome: Option<EnqueueFailureClass>,
    ) -> KumoError {
        let category = err.category();
        let code = Self::trusted_redis_code(err);
        let msg = match outcome {
            Some(outcome) => format!(
                "{context} failed (outcome={}, category={category}, code={code})",
                outcome.as_str()
            ),
            None => format!("{context} failed (category={category}, code={code})"),
        };
        KumoError::store_msg(msg)
    }

    fn sanitize_store_error(err: &KumoError) -> KumoError {
        match err {
            KumoError::Store { context, source } => {
                if let Some(redis_err) = source.downcast_ref::<redis::RedisError>() {
                    Self::sanitized_redis_error(context, redis_err, None)
                } else {
                    KumoError::store_msg(format!("{context} failed"))
                }
            }
            _ => KumoError::store_msg("redis frontier operation failed"),
        }
    }

    fn map_redis_error(
        &self,
        generation: u64,
        context: &'static str,
        err: redis::RedisError,
    ) -> KumoError {
        self.connections.handle_error(generation, &err);
        let sanitized = Self::sanitized_redis_error(context, &err, None);
        self.health_latch.latch_owned(sanitized);
        KumoError::store(context, err)
    }

    fn next_id(&self, prefix: &str) -> String {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{sequence:020}-{}", now_ms(), self.worker_id)
    }

    fn serialize_request(queued: &FrontierRequest) -> Result<String, KumoError> {
        serde_json::to_string(&StoredFrontierRequest::from(queued)).map_err(|_| {
            KumoError::store_msg("serialize redis frontier request failed (category=serialization)")
        })
    }

    fn priority_score(queued: &FrontierRequest) -> i32 {
        queued.request().priority_value().saturating_neg()
    }

    fn ready_member(&self, request: String) -> Result<String, KumoError> {
        serde_json::to_string(&RedisReadyRequest {
            id: self.next_id("ready"),
            request,
        })
        .map_err(|_| {
            KumoError::store_msg("serialize redis ready member failed (category=serialization)")
        })
    }

    fn request_from_ready_member(member: &str) -> Result<FrontierRequest, KumoError> {
        let ready: RedisReadyRequest = serde_json::from_str(member).map_err(|_| {
            KumoError::store_msg("parse redis ready member failed (category=deserialization)")
        })?;
        Self::deserialize_request(&ready.request)
    }

    fn deserialize_request(raw: &str) -> Result<FrontierRequest, KumoError> {
        let stored: StoredFrontierRequest = serde_json::from_str(raw).map_err(|_| {
            KumoError::store_msg("parse redis frontier request failed (category=deserialization)")
        })?;
        FrontierRequest::try_from(stored).map_err(|_| {
            KumoError::store_msg("invalid stored redis frontier request (category=deserialization)")
        })
    }

    async fn reclaim_expired_leases(&self, leased: &mut CachedConnection) -> Result<(), KumoError> {
        let generation = leased.generation();
        eval_cached_script::<i64>(
            &RECLAIM_LEASES_SCRIPT_CACHED,
            leased.conn_mut(),
            &[&self.leases_key, &self.lease_deadlines_key, &self.ready_key],
            |cmd| {
                cmd.arg(now_ms())
                    .arg(REDIS_BATCH_LIMIT)
                    .arg(self.next_id("ready-reclaim"));
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| self.map_redis_error(generation, "redis reclaim leases", e.into_redis_error()))
    }

    async fn promote_due_delayed(&self, leased: &mut CachedConnection) -> Result<(), KumoError> {
        let generation = leased.generation();
        eval_cached_script::<i64>(
            &PROMOTE_DELAYED_SCRIPT_CACHED,
            leased.conn_mut(),
            &[&self.delayed_key, &self.ready_key],
            |cmd| {
                cmd.arg(now_ms()).arg(REDIS_BATCH_LIMIT);
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| {
            self.map_redis_error(generation, "redis promote delayed", e.into_redis_error())
        })
    }

    async fn prepare_ready_queue(&self, leased: &mut CachedConnection) -> Result<(), KumoError> {
        self.reclaim_expired_leases(leased).await?;
        self.promote_due_delayed(leased).await?;
        self.migrate_legacy_queue(leased).await
    }

    async fn migrate_legacy_queue(&self, leased: &mut CachedConnection) -> Result<(), KumoError> {
        let generation = leased.generation();
        eval_cached_script::<i64>(
            &MIGRATE_LEGACY_QUEUE_SCRIPT_CACHED,
            leased.conn_mut(),
            &[&self.queue_key, &self.ready_key],
            |cmd| {
                cmd.arg(REDIS_BATCH_LIMIT).arg(self.next_id("ready-legacy"));
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| {
            self.map_redis_error(
                generation,
                "redis migrate legacy queue",
                e.into_redis_error(),
            )
        })
    }

    async fn lease_payload(
        &self,
        lease_id: &FrontierLeaseId,
        leased: &mut CachedConnection,
    ) -> Result<Option<RedisLeaseValue>, KumoError> {
        let generation = leased.generation();
        let raw: Option<String> = leased
            .conn_mut()
            .hget(&self.leases_key, lease_id.as_str())
            .await
            .map_err(|e| self.map_redis_error(generation, "redis lease payload", e))?;
        match raw {
            Some(raw) => match serde_json::from_str::<RedisLeaseValue>(&raw) {
                Ok(payload) => Ok(Some(payload)),
                Err(_) => {
                    let err = KumoError::store_msg(
                        "parse redis lease payload failed (category=deserialization)",
                    );
                    self.health_latch.latch_ref(&err);
                    Err(err)
                }
            },
            None => Ok(None),
        }
    }

    async fn zcard_or_latch(&self, leased: &mut CachedConnection, key: &str) -> Option<usize> {
        let generation = leased.generation();
        match leased.conn_mut().zcard(key).await {
            Ok(count) => Some(count),
            Err(err) => {
                let _ = self.map_redis_error(generation, "redis zcard", err);
                None
            }
        }
    }

    fn log_write_failure(
        &self,
        operation: &str,
        queued: &FrontierRequest,
        outcome: EnqueueFailureClass,
        category: &str,
        code: &str,
        detail: &str,
    ) {
        let target = redacted_url_target(queued.request().url());
        let depth = queued.depth();
        let retry_count = queued.retry_count();
        match outcome {
            EnqueueFailureClass::KnownPartialWrite | EnqueueFailureClass::PossiblePartialWrite => {
                tracing::error!(
                    operation,
                    queue_key = %self.queue_key,
                    target = %target,
                    depth,
                    retry_count,
                    outcome = outcome.as_str(),
                    category,
                    code,
                    detail,
                    "redis frontier write ended in partial or unverified state"
                );
            }
            EnqueueFailureClass::ConfirmedPreMutation
            | EnqueueFailureClass::ConfirmedCompensated
            | EnqueueFailureClass::AmbiguousNetwork => {
                tracing::warn!(
                    operation,
                    queue_key = %self.queue_key,
                    target = %target,
                    depth,
                    retry_count,
                    outcome = outcome.as_str(),
                    category,
                    code,
                    detail,
                    "redis frontier write did not confirm completion"
                );
            }
        }
    }

    fn log_redis_write_error(
        &self,
        operation: &str,
        queued: &FrontierRequest,
        err: &redis::RedisError,
        is_lua_script: bool,
    ) {
        let outcome = classify_redis_write_error(err, is_lua_script);
        let detail = err.to_string();
        self.log_write_failure(
            operation,
            queued,
            outcome,
            err.category(),
            err.code().unwrap_or("none"),
            &detail,
        );
    }

    async fn acquire_write_conn(
        &self,
        operation: &str,
        queued: &FrontierRequest,
    ) -> Option<CachedConnection> {
        match self.conn().await {
            Ok(leased) => Some(leased),
            Err(err) => {
                self.log_write_failure(
                    operation,
                    queued,
                    EnqueueFailureClass::ConfirmedPreMutation,
                    "connection",
                    "none",
                    &err.to_string(),
                );
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl Frontier for RedisFrontier {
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
        // Serialize and build the ready member before touching Redis so local
        // encoding errors never mutate Redis state.
        let queued = FrontierRequest::new(request, depth, 0);
        let entry = match Self::serialize_request(&queued) {
            Ok(entry) => entry,
            Err(err) => {
                self.log_write_failure(
                    "push_request",
                    &queued,
                    EnqueueFailureClass::ConfirmedPreMutation,
                    "serialization",
                    "none",
                    "failed to serialize request before enqueue",
                );
                self.health_latch.latch_owned(err);
                return false;
            }
        };
        let member = match self.ready_member(entry) {
            Ok(member) => member,
            Err(err) => {
                self.log_write_failure(
                    "push_request",
                    &queued,
                    EnqueueFailureClass::ConfirmedPreMutation,
                    "serialization",
                    "none",
                    "failed to serialize ready member before enqueue",
                );
                self.health_latch.latch_owned(err);
                return false;
            }
        };

        let dont_filter = queued.request().dont_filter_enabled();
        let dedup_key = if dont_filter {
            ""
        } else {
            queued.request().dedup_key()
        };
        let score = Self::priority_score(&queued);

        let Some(mut leased) = self.acquire_write_conn("push_request", &queued).await else {
            return false;
        };
        let generation = leased.generation();

        // `Frontier::push_request` returns `bool`, so duplicates, confirmed
        // rejections, ambiguous network failures, and partial writes all
        // return `false`; never return `true` unless Redis explicitly confirms
        // `"ENQUEUED"`. Any non-`"ENQUEUED"` / non-`"DUPLICATE"` outcome latches
        // a health error for `check_health`.
        let result: Result<(String, String), ScriptExecError> = eval_cached_script(
            &ENQUEUE_SCRIPT_CACHED,
            leased.conn_mut(),
            &[&self.seen_key, &self.ready_key],
            |cmd| {
                cmd.arg(if dont_filter { "1" } else { "0" })
                    .arg(dedup_key)
                    .arg(score)
                    .arg(member);
            },
        )
        .await;

        match result {
            Ok((status, detail)) => match status.as_str() {
                "ENQUEUED" => true,
                "DUPLICATE" => false,
                "REJECTED_PRE_MUTATION" => {
                    self.log_write_failure(
                        "push_request",
                        &queued,
                        EnqueueFailureClass::ConfirmedPreMutation,
                        "lua_script",
                        "none",
                        &detail,
                    );
                    self.health_latch.latch_owned(KumoError::store_msg(format!(
                        "redis enqueue failed (outcome={})",
                        EnqueueFailureClass::ConfirmedPreMutation.as_str()
                    )));
                    false
                }
                "REJECTED_COMPENSATED" => {
                    self.log_write_failure(
                        "push_request",
                        &queued,
                        EnqueueFailureClass::ConfirmedCompensated,
                        "lua_script",
                        "none",
                        &detail,
                    );
                    self.health_latch.latch_owned(KumoError::store_msg(format!(
                        "redis enqueue failed (outcome={})",
                        EnqueueFailureClass::ConfirmedCompensated.as_str()
                    )));
                    false
                }
                "PARTIAL_WRITE" => {
                    self.log_write_failure(
                        "push_request",
                        &queued,
                        EnqueueFailureClass::KnownPartialWrite,
                        "lua_script",
                        "none",
                        &detail,
                    );
                    self.health_latch.latch_owned(KumoError::store_msg(format!(
                        "redis enqueue failed (outcome={})",
                        EnqueueFailureClass::KnownPartialWrite.as_str()
                    )));
                    false
                }
                "PARTIAL_OR_UNKNOWN" => {
                    self.log_write_failure(
                        "push_request",
                        &queued,
                        EnqueueFailureClass::PossiblePartialWrite,
                        "lua_script",
                        "none",
                        &detail,
                    );
                    self.health_latch.latch_owned(KumoError::store_msg(format!(
                        "redis enqueue failed (outcome={})",
                        EnqueueFailureClass::PossiblePartialWrite.as_str()
                    )));
                    false
                }
                unexpected => {
                    let msg = format!("unexpected enqueue status `{unexpected}`: {detail}");
                    self.log_write_failure(
                        "push_request",
                        &queued,
                        EnqueueFailureClass::PossiblePartialWrite,
                        "lua_script",
                        "none",
                        &msg,
                    );
                    self.health_latch.latch_owned(KumoError::store_msg(format!(
                        "redis enqueue returned unexpected status (outcome={})",
                        EnqueueFailureClass::PossiblePartialWrite.as_str()
                    )));
                    false
                }
            },
            Err(ScriptExecError::EvalSha(err)) => {
                self.connections.handle_error(generation, &err);
                self.log_redis_write_error("push_request", &queued, &err, true);
                self.health_latch.latch_owned(Self::sanitized_redis_error(
                    "redis enqueue",
                    &err,
                    Some(classify_redis_write_error(&err, true)),
                ));
                false
            }
            Err(ScriptExecError::ScriptLoad(err)) => {
                self.connections.handle_error(generation, &err);
                let detail = format!(
                    "SCRIPT LOAD failed after confirmed NOSCRIPT (script cache population status unknown; frontier keys not mutated): {err}"
                );
                self.log_write_failure(
                    "push_request_script_load",
                    &queued,
                    EnqueueFailureClass::ConfirmedPreMutation,
                    err.category(),
                    err.code().unwrap_or("none"),
                    &detail,
                );
                self.health_latch.latch_owned(Self::sanitized_redis_error(
                    "redis enqueue script load",
                    &err,
                    Some(EnqueueFailureClass::ConfirmedPreMutation),
                ));
                false
            }
        }
    }

    async fn push_request_force(&self, queued: FrontierRequest) {
        // Serialize and prepare payloads before opening a Redis connection.
        // `Frontier::push_request_force` returns `()`, so failures are logged
        // and latched for `check_health`.
        let entry = match Self::serialize_request(&queued) {
            Ok(entry) => entry,
            Err(err) => {
                self.log_write_failure(
                    "push_request_force",
                    &queued,
                    EnqueueFailureClass::ConfirmedPreMutation,
                    "serialization",
                    "none",
                    "failed to serialize request before forced enqueue",
                );
                self.health_latch.latch_owned(err);
                return;
            }
        };

        let scheduled_at = queued.scheduled_at().and_then(system_time_to_ms);
        if let Some(score) = scheduled_at.filter(|&scheduled_at| scheduled_at > now_ms()) {
            let ready_member = match self.ready_member(entry.clone()) {
                Ok(ready_member) => ready_member,
                Err(err) => {
                    self.log_write_failure(
                        "push_request_force_delayed",
                        &queued,
                        EnqueueFailureClass::ConfirmedPreMutation,
                        "serialization",
                        "none",
                        "failed to serialize ready member before delayed enqueue",
                    );
                    self.health_latch.latch_owned(err);
                    return;
                }
            };
            let delayed = RedisDelayedRequest {
                id: self.next_id("delayed"),
                request: entry,
                priority_score: Self::priority_score(&queued),
                ready_member,
            };
            let member = match serde_json::to_string(&delayed) {
                Ok(member) => member,
                Err(_) => {
                    self.log_write_failure(
                        "push_request_force_delayed",
                        &queued,
                        EnqueueFailureClass::ConfirmedPreMutation,
                        "serialization",
                        "none",
                        "failed to serialize delayed member before enqueue",
                    );
                    self.health_latch.latch_owned(KumoError::store_msg(
                        "serialize redis delayed member failed (category=serialization)",
                    ));
                    return;
                }
            };
            let Some(mut leased) = self
                .acquire_write_conn("push_request_force_delayed", &queued)
                .await
            else {
                return;
            };
            let generation = leased.generation();
            let result: redis::RedisResult<()> = leased
                .conn_mut()
                .zadd(&self.delayed_key, member, score)
                .await;
            if let Err(err) = result {
                self.connections.handle_error(generation, &err);
                self.log_redis_write_error("push_request_force_delayed", &queued, &err, false);
                self.health_latch.latch_owned(Self::sanitized_redis_error(
                    "redis push force delayed",
                    &err,
                    Some(classify_redis_write_error(&err, false)),
                ));
            }
        } else {
            let member = match self.ready_member(entry) {
                Ok(member) => member,
                Err(err) => {
                    self.log_write_failure(
                        "push_request_force",
                        &queued,
                        EnqueueFailureClass::ConfirmedPreMutation,
                        "serialization",
                        "none",
                        "failed to serialize ready member before forced enqueue",
                    );
                    self.health_latch.latch_owned(err);
                    return;
                }
            };
            let Some(mut leased) = self.acquire_write_conn("push_request_force", &queued).await
            else {
                return;
            };
            let generation = leased.generation();
            let result: redis::RedisResult<()> = leased
                .conn_mut()
                .zadd(&self.ready_key, member, Self::priority_score(&queued))
                .await;
            if let Err(err) = result {
                self.connections.handle_error(generation, &err);
                self.log_redis_write_error("push_request_force", &queued, &err, false);
                self.health_latch.latch_owned(Self::sanitized_redis_error(
                    "redis push force",
                    &err,
                    Some(classify_redis_write_error(&err, false)),
                ));
            }
        }
    }

    async fn pop_request(&self) -> Option<FrontierRequest> {
        let mut leased = self.conn().await.ok()?;
        self.prepare_ready_queue(&mut leased).await.ok()?;
        let generation = leased.generation();
        let member: Option<String> = match eval_cached_script(
            &POP_READY_SCRIPT_CACHED,
            leased.conn_mut(),
            &[&self.ready_key],
            |_| {},
        )
        .await
        {
            Ok(member) => member,
            Err(err) => {
                let _ =
                    self.map_redis_error(generation, "redis pop request", err.into_redis_error());
                return None;
            }
        };
        let member = member?;
        match Self::request_from_ready_member(&member) {
            Ok(request) => Some(request),
            Err(err) => {
                self.health_latch.latch_owned(err);
                None
            }
        }
    }

    async fn lease_request(&self, ttl: Duration) -> Option<FrontierLease> {
        self.try_lease_request(ttl).await.ok().flatten()
    }

    async fn try_lease_request(&self, ttl: Duration) -> Result<Option<FrontierLease>, KumoError> {
        self.health_latch.check()?;
        let mut leased = self
            .conn()
            .await
            .map_err(|e| Self::sanitize_store_error(&e))?;
        self.prepare_ready_queue(&mut leased)
            .await
            .map_err(|e| Self::sanitize_store_error(&e))?;

        let id = FrontierLeaseId::new(self.next_id("redis-lease"));
        let expires_at = SystemTime::now() + ttl;
        let Some(expires_at_ms) = system_time_to_ms(expires_at) else {
            return Ok(None);
        };
        let generation = leased.generation();
        let result: Option<(String, u32)> = eval_cached_script(
            &LEASE_SCRIPT_CACHED,
            leased.conn_mut(),
            &[
                &self.ready_key,
                &self.leases_key,
                &self.lease_deadlines_key,
                &self.delivery_counts_key,
            ],
            |cmd| {
                cmd.arg(id.as_str()).arg(expires_at_ms);
            },
        )
        .await
        .map_err(|e| {
            let redis_err = e.into_redis_error();
            self.connections.handle_error(generation, &redis_err);
            let sanitized = Self::sanitized_redis_error("redis lease request", &redis_err, None);
            self.health_latch.latch_ref(&sanitized);
            sanitized
        })?;

        let Some((raw, delivery_count)) = result else {
            return Ok(None);
        };
        let request = match Self::deserialize_request(&raw) {
            Ok(request) => request,
            Err(err) => {
                self.health_latch.latch_ref(&err);
                return Err(err);
            }
        };
        Ok(Some(FrontierLease::new(
            id,
            request,
            Some(expires_at),
            delivery_count,
        )))
    }

    async fn check_health(&self) -> Result<(), KumoError> {
        self.health_latch.check()
    }

    async fn ack_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let mut leased = self.conn().await?;
        let generation = leased.generation();
        eval_cached_script::<i64>(
            &ACK_SCRIPT_CACHED,
            leased.conn_mut(),
            &[
                &self.leases_key,
                &self.lease_deadlines_key,
                &self.delivery_counts_key,
            ],
            |cmd| {
                cmd.arg(lease_id.as_str());
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| self.map_redis_error(generation, "redis ack lease", e.into_redis_error()))
    }

    async fn release_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let mut leased = self.conn().await?;
        let Some(payload) = self.lease_payload(lease_id, &mut leased).await? else {
            return Ok(());
        };
        let queued = match Self::deserialize_request(&payload.request) {
            Ok(queued) => queued,
            Err(err) => {
                self.health_latch.latch_ref(&err);
                return Err(err);
            }
        };
        let member = match self.ready_member(payload.request) {
            Ok(member) => member,
            Err(err) => {
                self.health_latch.latch_ref(&err);
                return Err(err);
            }
        };
        let generation = leased.generation();
        eval_cached_script::<i64>(
            &RELEASE_SCRIPT_CACHED,
            leased.conn_mut(),
            &[&self.leases_key, &self.lease_deadlines_key, &self.ready_key],
            |cmd| {
                cmd.arg(lease_id.as_str())
                    .arg(Self::priority_score(&queued))
                    .arg(member);
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| self.map_redis_error(generation, "redis release lease", e.into_redis_error()))
    }

    async fn dead_letter(
        &self,
        lease_id: &FrontierLeaseId,
        reason: DeadLetterReason,
    ) -> Result<(), KumoError> {
        let mut leased = self.conn().await?;
        let generation = leased.generation();
        eval_cached_script::<i64>(
            &DEAD_LETTER_SCRIPT_CACHED,
            leased.conn_mut(),
            &[
                &self.leases_key,
                &self.lease_deadlines_key,
                &self.dead_letters_key,
                &self.delivery_counts_key,
            ],
            |cmd| {
                cmd.arg(lease_id.as_str())
                    .arg(reason.as_str())
                    .arg(now_ms());
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| self.map_redis_error(generation, "redis dead letter", e.into_redis_error()))
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn next_ready_delay(&self) -> Option<Duration> {
        let mut leased = self.conn().await.ok()?;
        let generation = leased.generation();
        let due: Vec<(String, f64)> = match leased
            .conn_mut()
            .zrange_withscores(&self.delayed_key, 0, 0)
            .await
        {
            Ok(due) => due,
            Err(err) => {
                let _ = self.map_redis_error(generation, "redis next ready delay", err);
                return None;
            }
        };
        let (_, score) = due.into_iter().next()?;
        let score = u64::try_from(score.max(0.0) as u128).ok()?;
        Some(
            system_time_from_ms(score)
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO),
        )
    }

    async fn len(&self) -> usize {
        let Ok(mut leased) = self.conn().await else {
            return 0;
        };
        if self.prepare_ready_queue(&mut leased).await.is_err() {
            return 0;
        }
        let Some(queued) = self.zcard_or_latch(&mut leased, &self.ready_key).await else {
            return 0;
        };
        let Some(delayed) = self.zcard_or_latch(&mut leased, &self.delayed_key).await else {
            return 0;
        };
        queued + delayed
    }

    async fn flush(&self) -> Result<(), KumoError> {
        self.health_latch.check()
    }
}
