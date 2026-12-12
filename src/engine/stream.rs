use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use crate::{
    error::KumoError,
    logging::{event, target},
    spider::Spider,
};

use super::builder::CrawlEngine;

pub(super) struct StreamCancellation {
    tx: tokio::sync::watch::Sender<bool>,
    delivered_items: AtomicUsize,
}

impl StreamCancellation {
    pub(super) fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(false);
        Self {
            tx,
            delivered_items: AtomicUsize::new(0),
        }
    }

    pub(super) fn cancel(&self) {
        self.tx.send_replace(true);
    }

    pub(super) fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub(super) async fn cancelled(&self) {
        let mut receiver = self.tx.subscribe();
        loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    pub(super) fn record_delivery(&self) {
        self.delivered_items.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn delivered_items(&self) -> u64 {
        self.delivered_items.load(Ordering::Relaxed) as u64
    }
}

impl CrawlEngine {
    /// Run the crawl in the background and stream items as they are scraped.
    ///
    /// Unlike [`run`](Self::run), this returns immediately with an [`ItemStream`].
    /// The crawl engine runs in a spawned Tokio task; dropping the stream stops
    /// the crawl gracefully. Lease-backed frontiers are rejected before spawning.
    ///
    /// # Example
    /// ```rust,ignore
    /// use tokio_stream::StreamExt;
    ///
    /// let mut stream = CrawlEngine::builder()
    ///     .concurrency(4)
    ///     .stream(MySpider)
    ///     .await?;
    ///
    /// while let Some(item) = stream.next().await {
    ///     println!("{}", item);
    /// }
    /// ```
    pub async fn stream<S>(self, spider: S) -> Result<ItemStream, KumoError>
    where
        S: Spider + 'static,
    {
        self.validate_durable_pairing(true)?;
        let buffer = self.stream_buffer;
        let (tx, rx) = tokio::sync::mpsc::channel(buffer);
        let cancelled = Arc::new(StreamCancellation::new());
        let mut engine = self;
        // The stream channel is the sole item queue; a BufferedStore would
        // otherwise hide whether an item was actually handed to the consumer.
        engine.store = None;
        engine.store_buffer = None;
        engine.stream_sender = Some(tx);
        engine.stream_cancelled = Some(cancelled.clone());
        tokio::spawn(async move {
            if let Err(e) = engine.run(spider).await {
                tracing::error!(
                    target: target::CRAWL,
                    event = event::CRAWL_STREAM_ERROR,
                    error = %e,
                    error_kind = e.kind().as_str(),
                    "crawl.stream_error"
                );
            }
        });
        Ok(ItemStream::new(rx, cancelled))
    }
}

/// An async stream of scraped items returned by [`CrawlEngine::stream`].
///
/// Implements [`tokio_stream::Stream`]`<Item = serde_json::Value>`.
/// Use [`tokio_stream::StreamExt::next`] to consume items one by one.
///
/// Dropping this stream immediately signals cancellation. In-flight requests
/// are allowed to finish, then the engine drains them and stops scheduling.
pub struct ItemStream {
    inner: tokio_stream::wrappers::ReceiverStream<serde_json::Value>,
    cancelled: Arc<StreamCancellation>,
}

impl ItemStream {
    pub(super) fn new(
        rx: tokio::sync::mpsc::Receiver<serde_json::Value>,
        cancelled: Arc<StreamCancellation>,
    ) -> Self {
        Self {
            inner: tokio_stream::wrappers::ReceiverStream::new(rx),
            cancelled,
        }
    }
}

impl Drop for ItemStream {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl tokio_stream::Stream for ItemStream {
    type Item = serde_json::Value;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}
