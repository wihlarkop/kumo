use std::{
    future::Future,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use async_trait::async_trait;
use chromiumoxide::page::Page;
use reqwest::header::HeaderMap;
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, sleep_until, timeout as tokio_timeout},
};

use super::{BrowserFetcher, config::WaitStrategy, fetcher::BrowserSession};
use crate::{
    error::KumoError,
    extract::{Response, response::ResponseBody},
    fetch::Fetcher,
    logging::{event, target},
    middleware::FetchRequest,
};

static STEALTH_PATCHES_JS: &str = include_str!("../stealth_patches.js");
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

struct CancelOnDrop(Option<oneshot::Sender<()>>);

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.0.take();
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            let _ = cancel.send(());
        }
    }
}

enum StopReason {
    Cancelled,
    TimedOut,
    Failed(KumoError),
}

enum CreateOutcome {
    Page(Page),
    LatePage(Page, StopReason),
    Poisoned(StopReason),
    Failed(KumoError),
}

struct AdmissionGuard {
    session: Arc<BrowserSession>,
    tabs: Arc<tokio::sync::Semaphore>,
    armed: bool,
}

struct PageJob {
    url: String,
    user_agent: Option<String>,
    stealth: bool,
    wait_strategy: WaitStrategy,
    timeout: Duration,
    started: std::time::Instant,
}

impl AdmissionGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if self.armed {
            // This runs before the worker's owned permit is dropped, so an
            // unexpected panic cannot admit a replacement for an unknown tab.
            self.session.close(&self.tabs);
        }
    }
}

async fn bounded<T, F>(
    deadline: Instant,
    cancel: &mut oneshot::Receiver<()>,
    future: F,
) -> Result<T, StopReason>
where
    F: Future<Output = Result<T, KumoError>>,
{
    tokio::select! {
        biased;
        _ = sleep_until(deadline) => Err(StopReason::TimedOut),
        _ = cancel => Err(StopReason::Cancelled),
        result = future => result.map_err(StopReason::Failed),
    }
}

async fn close_browser_session(session: &BrowserSession, tabs: &tokio::sync::Semaphore) {
    session.close(tabs);
    if session
        .shutdown_started
        .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return;
    }
    let Ok(mut browser) = tokio_timeout(CLEANUP_TIMEOUT, session.browser.lock()).await else {
        return;
    };
    if let Some(browser) = browser.as_mut() {
        // This is a bounded best effort. Browser::Drop triggers the dependency's
        // kill-on-drop path, but neither path promises when a process exits.
        let _ = tokio_timeout(CLEANUP_TIMEOUT, browser.close()).await;
    }
}

async fn close_page(page: Page, session: &BrowserSession, tabs: &tokio::sync::Semaphore) -> bool {
    match tokio_timeout(CLEANUP_TIMEOUT, page.close()).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) | Err(_) => {
            close_browser_session(session, tabs).await;
            false
        }
    }
}

fn stop_error(reason: StopReason, timeout: Duration) -> KumoError {
    match reason {
        StopReason::Cancelled => KumoError::Browser("browser fetch cancelled".to_owned()),
        StopReason::TimedOut => {
            KumoError::Browser(format!("browser page work exceeded {timeout:?}"))
        }
        StopReason::Failed(error) => error,
    }
}

async fn fetch_page(
    session: &BrowserSession,
    tabs: &tokio::sync::Semaphore,
    job: PageJob,
    mut cancel: oneshot::Receiver<()>,
) -> Result<Response, KumoError> {
    let PageJob {
        url,
        user_agent,
        stealth,
        wait_strategy,
        timeout: timeout_budget,
        started,
    } = job;
    let Some(deadline) = Instant::now().checked_add(timeout_budget) else {
        return Err(KumoError::Browser(
            "browser timeout exceeds the timer range".to_owned(),
        ));
    };
    if session.closed.load(Ordering::Acquire) {
        return Err(KumoError::Browser("browser session is closed".to_owned()));
    }

    // Bound time waiting for the browser lock as page work; semaphore queue
    // wait happened before this worker started and remains excluded.
    let mut browser_guard = tokio::select! {
        biased;
        _ = sleep_until(deadline) => {
            return Err(KumoError::Browser(format!("browser page work exceeded {timeout_budget:?}")));
        }
        _ = &mut cancel => {
            return Err(KumoError::Browser("browser fetch cancelled".to_owned()));
        }
        guard = session.browser.lock() => guard,
    };
    if session.closed.load(Ordering::Acquire) {
        return Err(KumoError::Browser("browser session is closed".to_owned()));
    }
    let Some(browser) = browser_guard.as_ref() else {
        return Err(KumoError::Browser("browser session is closed".to_owned()));
    };
    if Instant::now() >= deadline {
        return Err(KumoError::Browser(format!(
            "browser page work exceeded {timeout_budget:?}"
        )));
    }
    match cancel.try_recv() {
        Ok(()) | Err(oneshot::error::TryRecvError::Closed) => {
            return Err(KumoError::Browser("browser fetch cancelled".to_owned()));
        }
        Err(oneshot::error::TryRecvError::Empty) => {}
    }
    let mut create_page = Box::pin(browser.new_page("about:blank"));
    let creation = tokio::select! {
        biased;
        result = &mut create_page => {
            match result {
                Ok(page) => CreateOutcome::Page(page),
                Err(error) => CreateOutcome::Failed(KumoError::Browser(error.to_string())),
            }
        }
        _ = sleep_until(deadline) => {
            let settled = tokio_timeout(CLEANUP_TIMEOUT, &mut create_page).await;
            match settled {
                Ok(Ok(page)) => CreateOutcome::LatePage(page, StopReason::TimedOut),
                Ok(Err(_)) | Err(_) => CreateOutcome::Poisoned(StopReason::TimedOut),
            }
        }
        _ = &mut cancel => {
            let settled = tokio_timeout(CLEANUP_TIMEOUT, &mut create_page).await;
            match settled {
                Ok(Ok(page)) => CreateOutcome::LatePage(page, StopReason::Cancelled),
                Ok(Err(_)) | Err(_) => CreateOutcome::Poisoned(StopReason::Cancelled),
            }
        }
    };
    drop(create_page);
    if matches!(
        &creation,
        CreateOutcome::Poisoned(_) | CreateOutcome::Failed(_)
    ) {
        session.close(tabs);
        if !session
            .shutdown_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            if let Some(browser) = browser_guard.as_mut() {
                let _ = tokio_timeout(CLEANUP_TIMEOUT, browser.close()).await;
            }
        }
    }
    drop(browser_guard);
    let page = match creation {
        CreateOutcome::Page(page) => page,
        CreateOutcome::LatePage(page, reason) => {
            close_page(page, session, tabs).await;
            return Err(stop_error(reason, timeout_budget));
        }
        CreateOutcome::Poisoned(reason) => {
            return Err(stop_error(reason, timeout_budget));
        }
        CreateOutcome::Failed(error) => {
            return Err(error);
        }
    };

    let work = async {
        if stealth {
            page.evaluate_on_new_document(STEALTH_PATCHES_JS)
                .await
                .map_err(|e| KumoError::Browser(e.to_string()))?;

            let stealth_ua = user_agent.as_deref().unwrap_or(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
                 AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/131.0.0.0 Safari/537.36",
            );
            page.enable_stealth_mode_with_agent(stealth_ua)
                .await
                .map_err(|e| KumoError::Browser(e.to_string()))?;
        } else if let Some(ua_str) = user_agent.as_deref() {
            page.enable_stealth_mode_with_agent(ua_str)
                .await
                .map_err(|e| KumoError::Browser(e.to_string()))?;
        }

        page.goto(url.as_str())
            .await
            .map_err(|e| KumoError::Browser(e.to_string()))?;

        match &wait_strategy {
            WaitStrategy::Navigation => {
                page.wait_for_navigation()
                    .await
                    .map_err(|e| KumoError::Browser(e.to_string()))?;
            }
            WaitStrategy::Selector(selector) => {
                page.find_element(selector.as_str()).await.map_err(|e| {
                    KumoError::Browser(format!("selector '{selector}' not found: {e}"))
                })?;
            }
            WaitStrategy::Millis(ms) => sleep(Duration::from_millis(*ms)).await,
        }

        page.content()
            .await
            .map_err(|e| KumoError::Browser(e.to_string()))
    };

    let html = match bounded(deadline, &mut cancel, work).await {
        Ok(html) => html,
        Err(reason) => {
            let primary = stop_error(reason, timeout_budget);
            close_page(page, session, tabs).await;
            return Err(primary);
        }
    };

    let response = Response::new(
        url,
        200,
        HeaderMap::new(),
        started.elapsed(),
        ResponseBody::Text(html),
    );
    if !close_page(page, session, tabs).await {
        tracing::warn!("browser tab cleanup failed; browser session admission was closed");
    }
    Ok(response)
}

#[async_trait]
impl Fetcher for BrowserFetcher {
    async fn fetch(&self, request: &FetchRequest) -> Result<Response, KumoError> {
        let started = std::time::Instant::now();
        let permit = self
            .tab_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| KumoError::Browser(e.to_string()))?;

        if request.proxy.is_some() && self.config.proxy.is_none() {
            tracing::warn!(
                target: target::REQUEST,
                event = event::REQUEST_PROXY_IGNORED,
                url = %request.url(),
                method = %request.method,
                "BrowserFetcher does not support per-request proxy rotation via ProxyRotator. \
                 Use BrowserConfig::proxy(url) to set a static proxy, or remove ProxyRotator \
                 when using the browser fetcher."
            );
        }

        let user_agent = self.config.user_agent.clone().or_else(|| {
            request
                .headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        });
        let url = request.url().to_owned();
        let session = self.session.clone();
        let tabs = self.tab_semaphore.clone();
        let timeout = self.config.timeout;
        let stealth = self.config.stealth;
        let wait_strategy = self.config.wait_strategy.clone();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let mut cancellation = CancelOnDrop(Some(cancel_tx));
        let worker = tokio::spawn(async move {
            let _permit = permit;
            let mut admission = AdmissionGuard {
                session: session.clone(),
                tabs: tabs.clone(),
                armed: true,
            };
            let result = fetch_page(
                &session,
                &tabs,
                PageJob {
                    url,
                    user_agent,
                    stealth,
                    wait_strategy,
                    timeout,
                    started,
                },
                cancel_rx,
            )
            .await;
            admission.disarm();
            result
        });

        let result = match worker.await {
            Ok(result) => result,
            Err(error) => {
                close_browser_session(&self.session, &self.tab_semaphore).await;
                Err(KumoError::Browser(format!(
                    "browser fetch worker failed: {error}"
                )))
            }
        };
        cancellation.disarm();
        result
    }
}
