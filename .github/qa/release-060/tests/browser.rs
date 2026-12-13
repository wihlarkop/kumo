use kumo::error::KumoError;
use kumo::extract::Response;
use kumo::fetch::{BrowserConfig, BrowserFetcher, Fetcher};
use kumo::middleware::FetchRequest;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Semaphore,
    task::JoinHandle,
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(15);

struct Fixture {
    state: PathBuf,
    origin: String,
    tasks: Vec<JoinHandle<()>>,
}

impl Fixture {
    async fn launch(mode: &str) -> (Self, Arc<BrowserFetcher>) {
        let state = std::env::temp_dir().join(format!("cdp-{mode}"));
        std::fs::create_dir(&state).unwrap();
        let launcher = PathBuf::from(std::env::var_os("QA_LAUNCHER").unwrap());
        let program = state.join("chrome");
        fn quote(value: &Path) -> String {
            format!("'{}'", value.to_string_lossy().replace('\'', "'\\''"))
        }
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nQA_CDP_MODE='{mode}' QA_CDP_STATE={} exec {} \"$@\"\n",
                quote(&state),
                quote(&launcher)
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

        let site = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", site.local_addr().unwrap());
        let proxy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let serve = tokio::spawn(async move {
            while let Ok((mut socket, addr)) = site.accept().await {
                assert!(addr.ip().is_loopback());
                tokio::spawn(async move {
                    let read = timeout(Duration::from_secs(2), async {
                        let mut header = Vec::new();
                        while header.len() < 8192 && !header.ends_with(b"\r\n\r\n") {
                            header.push(socket.read_u8().await?);
                        }
                        Ok::<(), std::io::Error>(())
                    })
                    .await;
                    if matches!(read, Ok(Ok(()))) {
                        let body = "<h1>Hosted CDP fixture</h1>";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                });
            }
        });
        let deny = tokio::spawn(async move {
            while let Ok((mut socket, _)) = proxy.accept().await {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let browser = BrowserFetcher::launch(
            BrowserConfig::headless()
                .executable(program)
                .proxy(proxy_url)
                .wait_for_selector("h1")
                .timeout(Duration::from_secs(8)),
            1,
        )
        .await
        .unwrap();
        (
            Self {
                state,
                origin,
                tasks: vec![serve, deny],
            },
            Arc::new(browser),
        )
    }

    async fn seen(&self, file: &str) {
        timeout(WAIT, async {
            while !self.state.join(file).exists() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("CDP relay did not observe {file}"));
    }

    fn release(&self) {
        std::fs::write(self.state.join("release-create"), b"").unwrap();
    }

    fn fetch(
        &self,
        browser: Arc<BrowserFetcher>,
    ) -> JoinHandle<Result<kumo::extract::Response, kumo::error::KumoError>> {
        let origin = self.origin.clone();
        tokio::spawn(async move { browser.fetch(&FetchRequest::new(origin, 0)).await })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[tokio::test]
async fn late_creation_closes_before_replacement() {
    let (fixture, browser) = Fixture::launch("late").await;
    let first = fixture.fetch(browser.clone());
    fixture.seen("held-create").await;
    let mut queued = fixture.fetch(browser);
    first.abort();
    assert!(matches!(first.await, Err(error) if error.is_cancelled()));
    assert!(
        timeout(Duration::from_millis(200), &mut queued)
            .await
            .is_err()
    );
    assert!(!fixture.state.join("create-2").exists());
    fixture.release();
    fixture.seen("close-page").await;
    let response = timeout(WAIT, queued).await.unwrap().unwrap().unwrap();
    assert!(response.text().unwrap().contains("Hosted CDP fixture"));
    fixture.seen("create-2").await;
    assert!(!fixture.state.join("create-before-close").exists());
    println!("late real Chrome target was closed and only then was the waiting fetch admitted");
}

async fn assert_admission_closed(result: Result<Response, KumoError>) {
    let semaphore = Semaphore::new(1);
    semaphore.close();
    let expected = semaphore.acquire().await.unwrap_err().to_string();
    match result {
        Err(KumoError::Browser(payload)) => {
            assert_eq!(payload, expected, "unexpected Browser error payload");
        }
        Err(other) => panic!("expected closed-semaphore Browser error, got {other:?}"),
        Ok(_) => panic!("expected closed-semaphore Browser error, got a successful response"),
    }
}

#[tokio::test]
async fn uncertain_creation_stops_admission() {
    let (fixture, browser) = Fixture::launch("uncertain").await;
    let first = fixture.fetch(browser.clone());
    fixture.seen("held-create").await;
    let queued = fixture.fetch(browser);
    first.abort();
    assert!(matches!(first.await, Err(error) if error.is_cancelled()));
    let result = timeout(Duration::from_secs(6), queued)
        .await
        .unwrap()
        .unwrap();
    assert_admission_closed(result).await;
    fixture.seen("close-browser").await;
    assert!(!fixture.state.join("create-2").exists());
    println!("admission closed after the bounded uncertain-creation recovery window");
}

#[tokio::test]
async fn close_failure_preserves_output_and_stops_admission() {
    let (fixture, browser) = Fixture::launch("close-error").await;
    let first = fixture.fetch(browser.clone());
    fixture.seen("close-rejected").await;
    let response = timeout(WAIT, first).await.unwrap().unwrap().unwrap();
    assert!(response.text().unwrap().contains("Hosted CDP fixture"));
    let result = timeout(Duration::from_secs(6), fixture.fetch(browser))
        .await
        .unwrap()
        .unwrap();
    assert_admission_closed(result).await;
    fixture.seen("close-browser").await;
    assert!(!fixture.state.join("create-2").exists());
    println!(
        "CDP close rejection preserved the completed response and prevented further admission"
    );
}
