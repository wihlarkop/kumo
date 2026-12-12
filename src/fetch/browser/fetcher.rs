use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use chromiumoxide::browser::Browser;
use tokio::{
    sync::{Mutex, Semaphore},
    task::JoinHandle,
};

use super::BrowserConfig;

/// Fetcher that drives a real Chromium browser via the Chrome DevTools Protocol.
///
/// One browser process is launched per `BrowserFetcher`; each call to `fetch`
/// opens a new tab, navigates, waits for content, and closes the tab.
pub struct BrowserFetcher {
    pub(super) session: Arc<BrowserSession>,
    pub(super) config: BrowserConfig,
    // Caps concurrent open tabs to the engine's concurrency setting.
    pub(super) tab_semaphore: Arc<Semaphore>,
}

pub(super) struct BrowserSession {
    pub(super) browser: Mutex<Option<Browser>>,
    pub(super) handler: Mutex<Option<JoinHandle<()>>>,
    pub(super) closed: AtomicBool,
    pub(super) shutdown_started: AtomicBool,
}

impl BrowserSession {
    pub(super) fn close(&self, tabs: &Semaphore) {
        self.closed.store(true, Ordering::Release);
        tabs.close();
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        // Drop Browser first so the dependency's child-process kill-on-drop
        // path is triggered before stopping the handler. This does not join or
        // guarantee process exit. Aborting earlier could prevent pending tab
        // cleanup commands from being serviced.
        drop(self.browser.get_mut().take());
        if let Some(handler) = self.handler.get_mut().take() {
            handler.abort();
        }
    }
}
