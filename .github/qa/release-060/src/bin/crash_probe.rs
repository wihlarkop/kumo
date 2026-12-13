use kumo::FileFrontier;
use kumo::prelude::*;
use kumo_hosted_release_qa::{GOOD, ItemSpider, WATCHDOG, engine, postgres_url, snapshot};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use std::path::PathBuf;

struct ExitAfterCommit(PathBuf);

#[async_trait::async_trait]
impl CrawlHook for ExitAfterCommit {
    async fn on_item_scraped(&self, _: &CrawlEvent) -> Result<(), KumoError> {
        let mut db = PgConnection::connect(&postgres_url()).await.unwrap();
        let rows: Vec<Value> = sqlx::query_scalar("SELECT data FROM qa_crash_probe ORDER BY id")
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert_eq!(rows, vec![json!({"marker": GOOD})]);
        let state = snapshot(&self.0);
        assert_eq!(state["leases"].as_array().unwrap().len(), 1);
        assert!(state["queue"].as_array().unwrap().is_empty());
        std::process::exit(73);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let dir = PathBuf::from(std::env::args_os().nth(1).unwrap());
    let store = PostgresStore::builder(postgres_url())
        .table("qa_crash_probe")
        .connect()
        .await
        .unwrap();
    let crawl = engine(FileFrontier::open(&dir).unwrap(), store, false).hook(ExitAfterCommit(dir));
    let outcome = tokio::time::timeout(
        WATCHDOG,
        crawl.run(ItemSpider {
            seed: true,
            marker: GOOD,
        }),
    )
    .await;
    panic!("did not reach commit-before-ack exit: {outcome:?}");
}
