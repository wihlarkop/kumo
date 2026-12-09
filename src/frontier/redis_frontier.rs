use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rand::Rng;
use redis::{AsyncCommands, Client};
use serde::{Deserialize, Serialize};

use crate::{
    error::KumoError,
    request::{CrawlRequest, FrontierRequest, StoredFrontierRequest},
};

use super::{DeadLetterReason, Frontier, FrontierLease, FrontierLeaseId};

const REDIS_BATCH_LIMIT: usize = 128;

// Atomically deduplicate and enqueue a pre-serialized ready member.
//
// Redis Lua scripts provide single-threaded isolation, not automatic rollback
// after runtime errors. To guarantee a failed enqueue never leaves a newly
// inserted dedup marker without corresponding queued work:
// 1. Validate all arguments and key types before any mutation.
// 2. Check `SISMEMBER` before mutating when deduplication is enabled.
// 3. Perform the larger `ZADD` write before `SADD`.
// 4. Wrap `SADD` in `redis.pcall`; if `SADD` fails, compensate with `ZREM` of
//    the unique member and return the Redis error reply.
const ENQUEUE_SCRIPT: &str = r#"
local dont_filter = ARGV[1]
if dont_filter ~= '0' and dont_filter ~= '1' then
  return redis.error_reply('ERR invalid dont_filter flag')
end

local score = tonumber(ARGV[3])
if not score or score ~= score or score == math.huge or score == -math.huge then
  return redis.error_reply('ERR invalid priority score')
end

local member = ARGV[4]
if not member or member == '' then
  return redis.error_reply('ERR empty ready member')
end

local ready_type = redis.call('TYPE', KEYS[2]).ok
if ready_type ~= 'none' and ready_type ~= 'zset' then
  return redis.error_reply('WRONGTYPE ready_key is ' .. ready_type)
end

if dont_filter == '0' then
  if KEYS[1] == KEYS[2] then
    return redis.error_reply('ERR seen_key and ready_key must be distinct')
  end

  local seen_type = redis.call('TYPE', KEYS[1]).ok
  if seen_type ~= 'none' and seen_type ~= 'set' then
    return redis.error_reply('WRONGTYPE seen_key is ' .. seen_type)
  end

  if redis.call('SISMEMBER', KEYS[1], ARGV[2]) == 1 then
    return 0
  end
end

local zadd_res = redis.pcall('ZADD', KEYS[2], ARGV[3], member)
if type(zadd_res) == 'table' and zadd_res.err then
  return redis.error_reply(zadd_res.err)
end

if dont_filter == '0' then
  local sadd_res = redis.pcall('SADD', KEYS[1], ARGV[2])
  if type(sadd_res) == 'table' and sadd_res.err then
    redis.pcall('ZREM', KEYS[2], member)
    return redis.error_reply(sadd_res.err)
  end
end

return 1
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedisWriteFailure {
    /// Redis explicitly rejected the command or failed before dispatch;
    /// the write did not leave a newly inserted dedup marker without queued work.
    Confirmed,
    /// A transport I/O error, timeout, or connection drop occurred after
    /// dispatch; Redis may have committed the atomic command or never received it.
    AmbiguousNetwork,
}

impl RedisWriteFailure {
    fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed_failure",
            Self::AmbiguousNetwork => "ambiguous_network_error",
        }
    }
}

fn classify_redis_write_error(err: &redis::RedisError) -> RedisWriteFailure {
    if !err.is_connection_refusal()
        && (err.is_io_error() || err.is_timeout() || err.is_connection_dropped())
    {
        RedisWriteFailure::AmbiguousNetwork
    } else {
        RedisWriteFailure::Confirmed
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
/// Lua script that validates key types before mutation and writes the ready
/// queue before the seen set, preventing a confirmed failure from marking a
/// request seen without queuing it.
///
/// # Error-Reporting Limitations
///
/// Because [`Frontier::push`] and [`Frontier::push_request`] return `bool`,
/// callers cannot distinguish a duplicate rejection from a confirmed Redis
/// failure or an ambiguous network outcome; all non-confirmed outcomes return
/// `false` and log structured warnings. Similarly, [`Frontier::push_force`]
/// and [`Frontier::push_request_force`] return `()` and log failures instead
/// of propagating a `Result`.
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
    client: Client,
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
}

impl RedisFrontier {
    /// Connect to Redis and verify the connection with a PING.
    pub async fn new(
        url: &str,
        queue_key: impl Into<String>,
        seen_key: impl Into<String>,
    ) -> Result<Self, KumoError> {
        let client = Client::open(url).map_err(|e| KumoError::store("redis connect", e))?;

        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| KumoError::store("redis get connection", e))?;

        let _pong: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(|e| KumoError::store("redis ping", e))?;

        let queue_key = queue_key.into();
        Ok(Self {
            client,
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
        })
    }

    /// Delete all Redis keys owned by this frontier to start a fresh crawl.
    pub async fn clear(&self) -> Result<(), KumoError> {
        let mut conn = self.conn().await?;
        redis::pipe()
            .del(&self.queue_key)
            .del(&self.ready_key)
            .del(&self.seen_key)
            .del(&self.delayed_key)
            .del(&self.leases_key)
            .del(&self.lease_deadlines_key)
            .del(&self.delivery_counts_key)
            .del(&self.dead_letters_key)
            .query_async::<()>(&mut conn)
            .await
            .map_err(|e| KumoError::store("redis clear", e))
    }

    async fn conn(&self) -> Result<redis::aio::MultiplexedConnection, KumoError> {
        self.client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| KumoError::store("redis connection", e))
    }

    fn next_id(&self, prefix: &str) -> String {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{sequence:020}-{}", now_ms(), self.worker_id)
    }

    fn serialize_request(queued: &FrontierRequest) -> Option<String> {
        serde_json::to_string(&StoredFrontierRequest::from(queued)).ok()
    }

    fn priority_score(queued: &FrontierRequest) -> i32 {
        queued.request().priority_value().saturating_neg()
    }

    fn ready_member(&self, request: String) -> Option<String> {
        serde_json::to_string(&RedisReadyRequest {
            id: self.next_id("ready"),
            request,
        })
        .ok()
    }

    fn request_from_ready_member(member: &str) -> Option<FrontierRequest> {
        let ready: RedisReadyRequest = serde_json::from_str(member).ok()?;
        Self::deserialize_request(&ready.request)
    }

    fn deserialize_request(raw: &str) -> Option<FrontierRequest> {
        serde_json::from_str::<StoredFrontierRequest>(raw)
            .ok()
            .and_then(|stored| FrontierRequest::try_from(stored).ok())
    }

    async fn reclaim_expired_leases(
        &self,
        conn: &mut redis::aio::MultiplexedConnection,
    ) -> Result<(), KumoError> {
        redis::cmd("EVAL")
            .arg(RECLAIM_LEASES_SCRIPT)
            .arg(3)
            .arg(&self.leases_key)
            .arg(&self.lease_deadlines_key)
            .arg(&self.ready_key)
            .arg(now_ms())
            .arg(REDIS_BATCH_LIMIT)
            .arg(self.next_id("ready-reclaim"))
            .query_async::<i64>(conn)
            .await
            .map(|_| ())
            .map_err(|e| KumoError::store("redis reclaim leases", e))
    }

    async fn promote_due_delayed(
        &self,
        conn: &mut redis::aio::MultiplexedConnection,
    ) -> Result<(), KumoError> {
        redis::cmd("EVAL")
            .arg(PROMOTE_DELAYED_SCRIPT)
            .arg(2)
            .arg(&self.delayed_key)
            .arg(&self.ready_key)
            .arg(now_ms())
            .arg(REDIS_BATCH_LIMIT)
            .query_async::<i64>(conn)
            .await
            .map(|_| ())
            .map_err(|e| KumoError::store("redis promote delayed", e))
    }

    async fn prepare_ready_queue(
        &self,
        conn: &mut redis::aio::MultiplexedConnection,
    ) -> Result<(), KumoError> {
        self.reclaim_expired_leases(conn).await?;
        self.promote_due_delayed(conn).await?;
        self.migrate_legacy_queue(conn).await
    }

    async fn migrate_legacy_queue(
        &self,
        conn: &mut redis::aio::MultiplexedConnection,
    ) -> Result<(), KumoError> {
        redis::cmd("EVAL")
            .arg(MIGRATE_LEGACY_QUEUE_SCRIPT)
            .arg(2)
            .arg(&self.queue_key)
            .arg(&self.ready_key)
            .arg(REDIS_BATCH_LIMIT)
            .arg(self.next_id("ready-legacy"))
            .query_async::<i64>(conn)
            .await
            .map(|_| ())
            .map_err(|e| KumoError::store("redis migrate legacy queue", e))
    }

    async fn lease_payload(
        &self,
        lease_id: &FrontierLeaseId,
        conn: &mut redis::aio::MultiplexedConnection,
    ) -> Option<RedisLeaseValue> {
        let raw: Option<String> = conn.hget(&self.leases_key, lease_id.as_str()).await.ok()?;
        serde_json::from_str(&raw?).ok()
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
        let Some(entry) = Self::serialize_request(&queued) else {
            tracing::warn!(
                url = queued.request().url(),
                outcome = "confirmed_failure",
                "redis frontier failed to serialize request before enqueue"
            );
            return false;
        };
        let Some(member) = self.ready_member(entry) else {
            tracing::warn!(
                url = queued.request().url(),
                outcome = "confirmed_failure",
                "redis frontier failed to serialize ready member before enqueue"
            );
            return false;
        };

        let dont_filter = queued.request().dont_filter_enabled();
        let dedup_key = if dont_filter {
            ""
        } else {
            queued.request().dedup_key()
        };
        let score = Self::priority_score(&queued);

        let mut conn = match self.conn().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = "confirmed_failure",
                    error = %err,
                    "redis frontier could not acquire connection before enqueue"
                );
                return false;
            }
        };

        // `Frontier::push_request` returns `bool`, so duplicates, confirmed
        // Redis errors, and ambiguous network failures all return `false`;
        // never return `true` unless Redis explicitly confirms enqueue (`1`).
        let result: redis::RedisResult<i64> = redis::cmd("EVAL")
            .arg(ENQUEUE_SCRIPT)
            .arg(2)
            .arg(&self.seen_key)
            .arg(&self.ready_key)
            .arg(if dont_filter { "1" } else { "0" })
            .arg(dedup_key)
            .arg(score)
            .arg(member)
            .query_async(&mut conn)
            .await;

        match result {
            Ok(1) => true,
            Ok(0) => false,
            Ok(unexpected) => {
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = "confirmed_failure",
                    reply = unexpected,
                    "redis frontier enqueue script returned unexpected reply"
                );
                false
            }
            Err(err) => {
                let outcome = classify_redis_write_error(&err);
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = outcome.as_str(),
                    category = err.category(),
                    code = err.code().unwrap_or("none"),
                    error = %err,
                    "redis frontier atomic enqueue failed"
                );
                false
            }
        }
    }

    async fn push_request_force(&self, queued: FrontierRequest) {
        // Serialize and prepare payloads before opening a Redis connection.
        // `Frontier::push_request_force` returns `()`, so failures are logged
        // rather than propagated to callers.
        let Some(entry) = Self::serialize_request(&queued) else {
            tracing::warn!(
                url = queued.request().url(),
                outcome = "confirmed_failure",
                "redis frontier failed to serialize request before forced enqueue"
            );
            return;
        };

        let scheduled_at = queued.scheduled_at().and_then(system_time_to_ms);
        if let Some(score) = scheduled_at.filter(|&scheduled_at| scheduled_at > now_ms()) {
            let Some(ready_member) = self.ready_member(entry.clone()) else {
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = "confirmed_failure",
                    "redis frontier failed to serialize ready member before delayed enqueue"
                );
                return;
            };
            let delayed = RedisDelayedRequest {
                id: self.next_id("delayed"),
                request: entry,
                priority_score: Self::priority_score(&queued),
                ready_member,
            };
            let Ok(member) = serde_json::to_string(&delayed) else {
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = "confirmed_failure",
                    "redis frontier failed to serialize delayed member before enqueue"
                );
                return;
            };
            let mut conn = match self.conn().await {
                Ok(conn) => conn,
                Err(err) => {
                    tracing::warn!(
                        url = queued.request().url(),
                        outcome = "confirmed_failure",
                        error = %err,
                        "redis frontier could not acquire connection before delayed enqueue"
                    );
                    return;
                }
            };
            let result: redis::RedisResult<()> = conn.zadd(&self.delayed_key, member, score).await;
            if let Err(err) = result {
                let outcome = classify_redis_write_error(&err);
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = outcome.as_str(),
                    category = err.category(),
                    code = err.code().unwrap_or("none"),
                    error = %err,
                    "redis frontier delayed forced enqueue failed"
                );
            }
        } else {
            let Some(member) = self.ready_member(entry) else {
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = "confirmed_failure",
                    "redis frontier failed to serialize ready member before forced enqueue"
                );
                return;
            };
            let mut conn = match self.conn().await {
                Ok(conn) => conn,
                Err(err) => {
                    tracing::warn!(
                        url = queued.request().url(),
                        outcome = "confirmed_failure",
                        error = %err,
                        "redis frontier could not acquire connection before forced enqueue"
                    );
                    return;
                }
            };
            let result: redis::RedisResult<()> = conn
                .zadd(&self.ready_key, member, Self::priority_score(&queued))
                .await;
            if let Err(err) = result {
                let outcome = classify_redis_write_error(&err);
                tracing::warn!(
                    url = queued.request().url(),
                    outcome = outcome.as_str(),
                    category = err.category(),
                    code = err.code().unwrap_or("none"),
                    error = %err,
                    "redis frontier forced enqueue failed"
                );
            }
        }
    }

    async fn pop_request(&self) -> Option<FrontierRequest> {
        let mut conn = self.conn().await.ok()?;
        self.prepare_ready_queue(&mut conn).await.ok()?;
        let member: Option<String> = redis::cmd("EVAL")
            .arg(POP_READY_SCRIPT)
            .arg(1)
            .arg(&self.ready_key)
            .query_async(&mut conn)
            .await
            .ok()?;
        Self::request_from_ready_member(&member?)
    }

    async fn lease_request(&self, ttl: Duration) -> Option<FrontierLease> {
        let mut conn = self.conn().await.ok()?;
        self.prepare_ready_queue(&mut conn).await.ok()?;

        let id = FrontierLeaseId::new(self.next_id("redis-lease"));
        let expires_at = SystemTime::now() + ttl;
        let expires_at_ms = system_time_to_ms(expires_at)?;
        let result: Option<(String, u32)> = redis::cmd("EVAL")
            .arg(LEASE_SCRIPT)
            .arg(4)
            .arg(&self.ready_key)
            .arg(&self.leases_key)
            .arg(&self.lease_deadlines_key)
            .arg(&self.delivery_counts_key)
            .arg(id.as_str())
            .arg(expires_at_ms)
            .query_async(&mut conn)
            .await
            .ok()?;

        let (raw, delivery_count) = result?;
        let request = Self::deserialize_request(&raw)?;
        Some(FrontierLease::new(
            id,
            request,
            Some(expires_at),
            delivery_count,
        ))
    }

    async fn ack_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let mut conn = self.conn().await?;
        redis::cmd("EVAL")
            .arg(ACK_SCRIPT)
            .arg(3)
            .arg(&self.leases_key)
            .arg(&self.lease_deadlines_key)
            .arg(&self.delivery_counts_key)
            .arg(lease_id.as_str())
            .query_async::<i64>(&mut conn)
            .await
            .map(|_| ())
            .map_err(|e| KumoError::store("redis ack lease", e))
    }

    async fn release_lease(&self, lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        let mut conn = self.conn().await?;
        let Some(lease) = self
            .lease_payload(lease_id, &mut conn)
            .await
            .and_then(|payload| {
                Self::deserialize_request(&payload.request).map(|queued| (payload, queued))
            })
        else {
            return Ok(());
        };
        let Some(member) = self.ready_member(lease.0.request) else {
            return Ok(());
        };
        redis::cmd("EVAL")
            .arg(RELEASE_SCRIPT)
            .arg(3)
            .arg(&self.leases_key)
            .arg(&self.lease_deadlines_key)
            .arg(&self.ready_key)
            .arg(lease_id.as_str())
            .arg(Self::priority_score(&lease.1))
            .arg(member)
            .query_async::<i64>(&mut conn)
            .await
            .map(|_| ())
            .map_err(|e| KumoError::store("redis release lease", e))
    }

    async fn dead_letter(
        &self,
        lease_id: &FrontierLeaseId,
        reason: DeadLetterReason,
    ) -> Result<(), KumoError> {
        let mut conn = self.conn().await?;
        redis::cmd("EVAL")
            .arg(DEAD_LETTER_SCRIPT)
            .arg(4)
            .arg(&self.leases_key)
            .arg(&self.lease_deadlines_key)
            .arg(&self.dead_letters_key)
            .arg(&self.delivery_counts_key)
            .arg(lease_id.as_str())
            .arg(reason.as_str())
            .arg(now_ms())
            .query_async::<i64>(&mut conn)
            .await
            .map(|_| ())
            .map_err(|e| KumoError::store("redis dead letter", e))
    }

    fn supports_leases(&self) -> bool {
        true
    }

    async fn next_ready_delay(&self) -> Option<Duration> {
        let mut conn = self.conn().await.ok()?;
        let due: Vec<(String, f64)> = conn.zrange_withscores(&self.delayed_key, 0, 0).await.ok()?;
        let (_, score) = due.into_iter().next()?;
        let score = u64::try_from(score.max(0.0) as u128).ok()?;
        Some(
            system_time_from_ms(score)
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO),
        )
    }

    async fn len(&self) -> usize {
        let Ok(mut conn) = self.conn().await else {
            return 0;
        };
        self.prepare_ready_queue(&mut conn).await.ok();
        let queued: usize = conn.zcard(&self.ready_key).await.unwrap_or(0);
        let delayed: usize = conn.zcard(&self.delayed_key).await.unwrap_or(0);
        queued + delayed
    }
}
