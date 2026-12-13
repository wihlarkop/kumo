use kumo::frontier::Frontier;
use kumo::prelude::*;
use kumo::{FileFrontier, RedisFrontier};
use kumo_hosted_release_qa::{
    BAD, GOOD, ItemSpider, PASSWORD, URL, WATCHDOG, engine, postgres_url, redis_url, snapshot,
};
use redis::aio::MultiplexedConnection;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection, SqliteConnection};
use std::{path::Path, time::Duration};
use tokio::{
    sync::broadcast,
    time::{sleep, timeout},
};

async fn admin() -> MultiplexedConnection {
    redis::Client::open(redis_url("default"))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

async fn redis_frontier(key: &str, user: &str) -> RedisFrontier {
    RedisFrontier::new(&redis_url(user), key, format!("{key}:seen"))
        .await
        .unwrap()
}

async fn redis_state(key: &str) -> (usize, usize, usize) {
    let mut connection = admin().await;
    redis::pipe()
        .cmd("HLEN")
        .arg(format!("{key}:leases"))
        .cmd("ZCARD")
        .arg(format!("{key}:ready"))
        .cmd("LLEN")
        .arg(format!("{key}:dead_letters"))
        .query_async(&mut connection)
        .await
        .unwrap()
}

fn file_state(dir: &Path) -> (usize, usize, usize) {
    let state = snapshot(dir);
    let count = |field: &str| state[field].as_array().unwrap().len();
    (count("leases"), count("queue"), count("dead_letters"))
}

async fn state(dir: &Path, redis_key: Option<&str>) -> (usize, usize, usize) {
    match redis_key {
        Some(key) => redis_state(key).await,
        None => file_state(dir),
    }
}

async fn wait_event(rx: &mut broadcast::Receiver<CrawlEvent>, buffered: bool) {
    timeout(WATCHDOG, async {
        loop {
            let event = rx.recv().await.unwrap();
            if (buffered && matches!(event, CrawlEvent::ItemScraped { .. }))
                || (!buffered && matches!(event, CrawlEvent::RequestStarted { .. }))
            {
                break;
            }
        }
    })
    .await
    .expect("engine reached the expected write boundary");
}

async fn pg_rows(connection: &mut PgConnection, table: &str) -> Vec<Value> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT data FROM {table} ORDER BY id"
    )))
    .fetch_all(connection)
    .await
    .unwrap()
}

async fn pg_case(table: &str, redis: bool, buffered: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("frontier");
    let key = redis.then_some(table);
    let db = postgres_url();
    let store = PostgresStore::builder(&db)
        .table(table)
        .connect()
        .await
        .unwrap();
    let mut query = PgConnection::connect(&db).await.unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "ALTER TABLE {table} ADD CONSTRAINT qa_rejected_marker CHECK (data->>'marker' <> 'fixture must reject this item')"
    ))).execute(&mut query).await.unwrap();
    let mut lock = PgConnection::connect(&db).await.unwrap();
    sqlx::query("BEGIN").execute(&mut lock).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("LOCK TABLE {table} IN SHARE MODE")))
        .execute(&mut lock)
        .await
        .unwrap();

    let initial_crawl = if let Some(key) = key {
        engine(redis_frontier(key, "default").await, store, buffered)
    } else {
        engine(FileFrontier::open(&dir).unwrap(), store, buffered)
    };
    let (tx, mut rx) = broadcast::channel(64);
    let task = tokio::spawn(initial_crawl.events(tx).run(ItemSpider {
        seed: true,
        marker: GOOD,
    }));
    wait_event(&mut rx, buffered).await;
    timeout(WATCHDOG, async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE relation = $1::regclass AND mode = 'RowExclusiveLock' AND NOT granted)"
            ).bind(table).fetch_one(&mut query).await.unwrap();
            if blocked { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("the real output INSERT waited on PostgreSQL");
    assert_eq!(state(&dir, key).await, (1, 0, 0));
    assert!(pg_rows(&mut query, table).await.is_empty());
    sqlx::query("COMMIT").execute(&mut lock).await.unwrap();
    assert_eq!(
        timeout(WATCHDOG, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .items_scraped,
        1
    );
    assert_eq!(
        pg_rows(&mut query, table).await,
        vec![json!({"marker":GOOD})]
    );
    assert_eq!(state(&dir, key).await, (0, 0, 0));

    // Seed one new delivery under a fresh frontier. A real constraint rejects it.
    let failed_dir = tmp.path().join("failed-frontier");
    let failed_key = format!("{table}:failure");
    let failure_key = redis.then_some(failed_key.as_str());
    let store = PostgresStore::builder(&db)
        .table(table)
        .connect()
        .await
        .unwrap();
    let crawl = if let Some(key) = failure_key {
        engine(redis_frontier(key, "default").await, store, buffered)
    } else {
        engine(FileFrontier::open(&failed_dir).unwrap(), store, buffered)
    };
    let error = timeout(
        WATCHDOG,
        crawl.run(ItemSpider {
            seed: true,
            marker: BAD,
        }),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        format!("{error:?}").contains("qa_rejected_marker"),
        "{error:?}"
    );
    assert_eq!(state(&failed_dir, failure_key).await, (0, 1, 0));
    assert_eq!(pg_rows(&mut query, table).await.len(), 1);

    let store = PostgresStore::builder(&db)
        .table(table)
        .connect()
        .await
        .unwrap();
    let replay = if let Some(key) = failure_key {
        engine(redis_frontier(key, "default").await, store, buffered)
    } else {
        engine(FileFrontier::open(&failed_dir).unwrap(), store, buffered)
    };
    let result = timeout(
        WATCHDOG,
        replay.run(ItemSpider {
            seed: false,
            marker: GOOD,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.items_scraped, 1);
    assert_eq!(
        pg_rows(&mut query, table).await,
        vec![json!({"marker":GOOD}); 2]
    );
    assert_eq!(state(&failed_dir, failure_key).await, (0, 0, 0));
    println!(
        "{table}: live blocked INSERT, retained lease, visible constraint failure and one replay"
    );
}

async fn sqlite_rows(connection: &mut SqliteConnection) -> Vec<Value> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT data FROM kumo_items ORDER BY id")
        .fetch_all(connection)
        .await
        .unwrap();
    rows.iter()
        .map(|item| serde_json::from_str(item).unwrap())
        .collect()
}

async fn sqlite_case(key: &str, buffered: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("items.db").display()
    );
    let store = SqliteStore::connect(&db).await.unwrap();
    let mut lock = SqliteConnection::connect(&db).await.unwrap();
    let mut query = SqliteConnection::connect(&db).await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut lock)
        .await
        .unwrap();
    let (tx, mut rx) = broadcast::channel(64);
    let task = tokio::spawn(
        engine(redis_frontier(key, "default").await, store, buffered)
            .events(tx)
            .run(ItemSpider {
                seed: true,
                marker: GOOD,
            }),
    );
    wait_event(&mut rx, buffered).await;
    assert!(!task.is_finished());
    assert_eq!(redis_state(key).await, (1, 0, 0));
    assert!(sqlite_rows(&mut query).await.is_empty());
    sqlx::query("COMMIT").execute(&mut lock).await.unwrap();
    assert_eq!(
        timeout(WATCHDOG, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .items_scraped,
        1
    );
    assert_eq!(sqlite_rows(&mut query).await, vec![json!({"marker":GOOD})]);
    assert_eq!(redis_state(key).await, (0, 0, 0));

    sqlx::query(
        "CREATE TRIGGER qa_reject BEFORE INSERT ON kumo_items
                 WHEN json_extract(NEW.data, '$.marker') = 'fixture must reject this item'
                 BEGIN SELECT RAISE(ABORT, 'qa_rejected_marker'); END",
    )
    .execute(&mut query)
    .await
    .unwrap();
    let key = format!("{key}:failure");
    let store = SqliteStore::connect(&db).await.unwrap();
    let error = timeout(
        WATCHDOG,
        engine(redis_frontier(&key, "default").await, store, buffered).run(ItemSpider {
            seed: true,
            marker: BAD,
        }),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        format!("{error:?}").contains("qa_rejected_marker"),
        "{error:?}"
    );
    assert_eq!(redis_state(&key).await, (0, 1, 0));
    assert_eq!(sqlite_rows(&mut query).await.len(), 1);

    let store = SqliteStore::connect(&db).await.unwrap();
    let result = timeout(
        WATCHDOG,
        engine(redis_frontier(&key, "default").await, store, buffered).run(ItemSpider {
            seed: false,
            marker: GOOD,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.items_scraped, 1);
    assert_eq!(
        sqlite_rows(&mut query).await,
        vec![json!({"marker":GOOD}); 2]
    );
    assert_eq!(redis_state(&key).await, (0, 0, 0));
    println!("{key}: held SQLite writer, Redis lease, surfaced trigger rejection and one replay");
}

#[tokio::test]
async fn file_postgres_direct() {
    pg_case("qa_file_pg_direct", false, false).await;
}
#[tokio::test]
async fn file_postgres_buffered() {
    pg_case("qa_file_pg_buffered", false, true).await;
}
#[tokio::test]
async fn redis_postgres_direct() {
    pg_case("qa_redis_pg_direct", true, false).await;
}
#[tokio::test]
async fn redis_postgres_buffered() {
    pg_case("qa_redis_pg_buffered", true, true).await;
}
#[tokio::test]
async fn redis_sqlite_direct() {
    sqlite_case("qa_redis_sqlite_direct", false).await;
}
#[tokio::test]
async fn redis_sqlite_buffered() {
    sqlite_case("qa_redis_sqlite_buffered", true).await;
}

async fn set_user(connection: &mut MultiplexedConnection, name: &str, denied: &[&str]) {
    let mut acl = redis::cmd("ACL");
    acl.arg("SETUSER")
        .arg(name)
        .arg("reset")
        .arg("on")
        .arg(format!(">{PASSWORD}"))
        .arg("~qa_acl:*")
        .arg("+@all")
        .arg(denied);
    acl.query_async::<()>(connection).await.unwrap();
}

#[tokio::test]
async fn redis_noscript_and_acl() {
    let mut connection = admin().await;
    redis::cmd("SCRIPT")
        .arg("FLUSH")
        .arg("SYNC")
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    set_user(&mut connection, "no_evalsha", &["-evalsha"]).await;
    let denied = redis_frontier("qa_acl:no_evalsha", "no_evalsha").await;
    assert!(!denied.push(URL.into(), 0).await);
    assert!(format!("{:?}", denied.check_health().await.unwrap_err()).contains("NOPERM"));
    assert_eq!(redis_state("qa_acl:no_evalsha").await, (0, 0, 0));

    set_user(&mut connection, "no_load", &["-eval", "-script|load"]).await;
    let cold = redis_frontier("qa_acl:cold", "no_load").await;
    assert!(!cold.push(URL.into(), 0).await);
    assert!(
        format!("{:?}", cold.check_health().await.unwrap_err())
            .contains("redis enqueue script load")
    );
    assert_eq!(redis_state("qa_acl:cold").await, (0, 0, 0));

    set_user(&mut connection, "sha_only", &["-eval"]).await;
    let allowed = redis_frontier("qa_acl:allowed", "sha_only").await;
    assert!(allowed.push(URL.into(), 0).await);
    let lease = allowed
        .try_lease_request(Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.request().request().url(), URL);
    allowed.ack_lease(lease.id()).await.unwrap();
    assert_eq!(redis_state("qa_acl:allowed").await, (0, 0, 0));

    // Once populated, the cache does not need SCRIPT LOAD for the enqueue.
    let warm = redis_frontier("qa_acl:warm", "no_load").await;
    assert!(warm.push(URL.into(), 0).await);
    assert_eq!(redis_state("qa_acl:warm").await, (0, 1, 0));
}

#[tokio::test]
async fn postgres_crash_between_commit_and_ack() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("frontier");
    let child_dir = dir.clone();
    let child = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_crash_probe"))
            .arg(child_dir)
            .output()
            .unwrap()
    });
    let result = timeout(WATCHDOG, child).await.unwrap().unwrap();
    assert_eq!(
        result.status.code(),
        Some(73),
        "{:?}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut pg = PgConnection::connect(&postgres_url()).await.unwrap();
    assert_eq!(
        pg_rows(&mut pg, "qa_crash_probe").await,
        vec![json!({"marker":GOOD})]
    );
    assert_eq!(file_state(&dir), (1, 0, 0));
    let recovered = FileFrontier::open(&dir).unwrap();
    assert_eq!(recovered.state().await.queued, 1);
    let store = PostgresStore::builder(postgres_url())
        .table("qa_crash_probe")
        .connect()
        .await
        .unwrap();
    let replay = engine(recovered, store, false).run(ItemSpider {
        seed: false,
        marker: GOOD,
    });
    assert_eq!(
        timeout(WATCHDOG, replay)
            .await
            .unwrap()
            .unwrap()
            .items_scraped,
        1
    );
    assert_eq!(
        pg_rows(&mut pg, "qa_crash_probe").await,
        vec![json!({"marker":GOOD}); 2]
    );
    assert_eq!(file_state(&dir), (0, 0, 0));
    println!(
        "observed committed PostgreSQL row before child exit; file lease replay produced one allowed duplicate"
    );
}

#[tokio::test]
async fn redis_lost_ack_reply_remains_an_error_without_replay() {
    struct Proxy(std::process::Child);
    impl Drop for Proxy {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let key = "qa_ack_reply";
    let upstream = redis_frontier(key, "default").await;
    // Establish the real ACK script in the upstream cache.
    assert!(upstream.push(format!("{URL}/warm"), 0).await);
    let warm = upstream
        .try_lease_request(Duration::from_secs(15))
        .await
        .unwrap()
        .unwrap();
    upstream.ack_lease(warm.id()).await.unwrap();
    assert!(upstream.push(URL.into(), 0).await);
    let lease = upstream
        .try_lease_request(Duration::from_secs(15))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(redis_state(key).await, (1, 0, 0));

    let dir = tempfile::tempdir().unwrap();
    let _proxy = Proxy(
        std::process::Command::new("python3")
            .arg(std::env::var("QA_RUNNER_SCRIPT").unwrap())
            .arg("--redis-ack-fault")
            .arg(dir.path())
            .spawn()
            .unwrap(),
    );
    let port = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(raw) = std::fs::read_to_string(dir.path().join("port")) {
                if let Ok(port) = raw.parse::<u16>() {
                    break port;
                }
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    let through_proxy = RedisFrontier::new(
        &format!("redis://default:{PASSWORD}@127.0.0.1:{port}/"),
        key,
        format!("{key}:seen"),
    )
    .await
    .unwrap();
    let result = timeout(Duration::from_secs(5), through_proxy.ack_lease(lease.id()))
        .await
        .unwrap();
    assert!(result.is_err(), "lost reply must not report successful ack");
    assert_eq!(
        std::fs::read(dir.path().join("attempts")).unwrap(),
        b":1\r\n"
    );
    assert_eq!(redis_state(key).await, (0, 0, 0));
    println!(
        "real Redis ACK mutated the lease once, but the lost reply remained visible as an error"
    );
}
