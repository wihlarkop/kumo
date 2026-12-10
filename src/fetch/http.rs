use std::{collections::HashMap, sync::Arc};

use bytes::Bytes;
use encoding_rs::{Encoding, UTF_8};
use mime::Mime;
use reqwest::{Client, header::HeaderValue};
use tokio::sync::RwLock;

use super::{Fetcher, client_policy::HttpClientPolicy};
use crate::{
    error::KumoError,
    extract::{Response, response::ResponseBody},
    logging::{event, target},
    middleware::FetchRequest,
};

const MAX_BOUNDED_INITIAL_CAPACITY: usize = 64 * 1024;

/// HTTP fetcher backed by `reqwest`. Handles TLS, redirects, and cookies
/// via the shared `Client` (which carries the cookie jar internally).
///
/// When `request.proxy` is set by a `ProxyRotator` middleware, the fetcher
/// lazily builds and caches a dedicated `Client` for that proxy URL so
/// connection pooling is preserved across requests through the same proxy.
/// Proxy clients inherit Kumo's User-Agent, pool size, request timeout,
/// response read timeout, max decoded response bytes, and TCP keepalive policy
/// while retaining isolated cookie jars and pools.
#[derive(Debug)]
pub struct HttpFetcher {
    client: Client,
    policy: HttpClientPolicy,
    proxy_clients: Arc<RwLock<HashMap<String, Client>>>,
    managed: bool,
}

impl HttpFetcher {
    pub fn new(client: Client, default_user_agent: impl Into<String>) -> Self {
        Self::with_policy(
            client,
            HttpClientPolicy::default_for(default_user_agent.into()),
        )
    }

    pub(crate) fn with_policy(client: Client, policy: HttpClientPolicy) -> Self {
        Self {
            client,
            policy,
            proxy_clients: Arc::new(RwLock::new(HashMap::new())),
            managed: false,
        }
    }

    pub(crate) fn managed(client: Client, policy: HttpClientPolicy) -> Self {
        Self {
            managed: true,
            ..Self::with_policy(client, policy)
        }
    }

    pub(crate) fn request_timeout(&self) -> Option<std::time::Duration> {
        self.policy.request_timeout()
    }

    /// Enforce an opt-in decoded entity-body limit (`max_bytes`) on responses
    /// fetched through both direct and per-proxy paths.
    ///
    /// Passing `0` permits only empty (0-byte) response bodies.
    pub fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.policy = self.policy.with_max_response_bytes(Some(max_bytes));
        self
    }

    pub(crate) async fn client_for(&self, request: &FetchRequest) -> Result<Client, KumoError> {
        let Some(ref proxy_url) = request.proxy else {
            return Ok(self.client.clone());
        };

        // Fast path: proxy client already cached.
        {
            let cache = self.proxy_clients.read().await;
            if let Some(client) = cache.get(proxy_url) {
                return Ok(client.clone());
            }
        }

        let proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(KumoError::Fetch)?;
        let builder = if self.managed {
            self.policy.managed_builder()
        } else {
            self.policy.reqwest_builder()
        };
        let new_client = builder.proxy(proxy).build().map_err(KumoError::Fetch)?;

        let mut cache = self.proxy_clients.write().await;
        Ok(cache.entry(proxy_url.clone()).or_insert(new_client).clone())
    }
}

#[async_trait::async_trait]
impl Fetcher for HttpFetcher {
    async fn fetch(&self, request: &FetchRequest) -> Result<Response, KumoError> {
        let client = self.client_for(request).await?;
        let outgoing = Self::build_request(&client, request)?;
        let start = std::time::Instant::now();
        let res = client.execute(outgoing).await.map_err(KumoError::Fetch)?;
        self.read_response(
            res,
            request,
            request.url().to_string(),
            start,
            std::time::Duration::ZERO,
        )
        .await
    }
}

impl HttpFetcher {
    pub(crate) fn build_request(
        client: &Client,
        request: &FetchRequest,
    ) -> Result<reqwest::Request, KumoError> {
        let mut builder = client.request(request.method.clone(), request.url());

        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }

        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }

        builder.build().map_err(KumoError::Fetch)
    }

    pub(crate) async fn read_response(
        &self,
        res: reqwest::Response,
        request: &FetchRequest,
        response_url: String,
        start: std::time::Instant,
        previous_network_time: std::time::Duration,
    ) -> Result<Response, KumoError> {
        let request_url = request.managed_identity().unwrap_or_else(|| request.url());
        let status = res.status().as_u16();
        let headers = res.headers().clone();

        // Decode as text for text-based MIME types; store raw bytes for binary payloads.
        let is_text =
            super::is_text_content_type_header(headers.get(reqwest::header::CONTENT_TYPE));

        let body = match self.policy.max_response_bytes() {
            None => {
                // Unlimited fast path: preserves reqwest::Response::text()/bytes() behavior.
                // Note that reqwest::Response::text() is feature-dependent: with Kumo's default
                // `reqwest` features (`charset` disabled), it performs lossy UTF-8 decoding
                // without `charset=` transcoding or BOM stripping; if `reqwest/charset` is
                // unified by another feature/dependency, reqwest uses `text_with_charset("utf-8")`.
                if is_text {
                    ResponseBody::Text(res.text().await.map_err(KumoError::Fetch)?)
                } else {
                    ResponseBody::Bytes(res.bytes().await.map_err(KumoError::Fetch)?)
                }
            }
            Some(max_bytes) => {
                let raw = read_bounded_bytes(res, request_url, status, max_bytes).await?;
                if is_text {
                    ResponseBody::Text(decode_bounded_text(
                        raw,
                        headers.get(reqwest::header::CONTENT_TYPE),
                    ))
                } else {
                    ResponseBody::Bytes(Bytes::from(raw))
                }
            }
        };
        let elapsed = previous_network_time.saturating_add(start.elapsed());
        let byte_count = match &body {
            ResponseBody::Text(s) => s.len() as u64,
            ResponseBody::Bytes(b) => b.len() as u64,
        };
        tracing::debug!(
            target: target::REQUEST,
            event = event::REQUEST_FETCH,
            url = %request_url,
            method = %request.method,
            status,
            bytes = byte_count,
            elapsed_ms = elapsed.as_millis(),
            "request.fetch"
        );

        Ok(Response::new(response_url, status, headers, elapsed, body))
    }
}

/// Incrementally read at most `max_bytes` decoded entity-body bytes using `Response::chunk()`.
///
/// With `reqwest`'s enabled decompression features (`gzip`, `brotli`, `deflate`),
/// `Response::chunk()` yields decompressed entity-body frames from `tower_http`'s
/// `DecompressionBody`. `Response::content_length()` is used only as a reliable
/// pre-read hint (it returns `None` for chunked or auto-decompressed responses).
/// Accumulation is checked prior to buffer growth and never silently truncates;
/// `max_bytes == 0` permits only an empty body.
async fn read_bounded_bytes(
    mut res: reqwest::Response,
    url: &str,
    status: u16,
    max_bytes: usize,
) -> Result<Vec<u8>, KumoError> {
    if let Some(exact_len) = res.content_length()
        && u64::try_from(max_bytes).is_ok_and(|limit| exact_len > limit)
    {
        return Err(KumoError::response_too_large(url, status, max_bytes, None));
    }

    let initial_cap = res
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| {
            len.min(max_bytes).min(MAX_BOUNDED_INITIAL_CAPACITY)
        });
    let mut buf = Vec::with_capacity(initial_cap);

    while let Some(chunk) = res.chunk().await.map_err(KumoError::Fetch)? {
        if chunk.is_empty() {
            continue;
        }

        let Some(new_len) = buf.len().checked_add(chunk.len()) else {
            let received = (buf.len() as u64).checked_add(chunk.len() as u64);
            return Err(KumoError::response_too_large(
                url, status, max_bytes, received,
            ));
        };
        if new_len > max_bytes {
            let received = u64::try_from(new_len).ok();
            return Err(KumoError::response_too_large(
                url, status, max_bytes, received,
            ));
        }

        // Cap capacity growth at `max_bytes` so `Vec` doubling does not allocate 2x `max_bytes`.
        if new_len > buf.capacity() {
            let target_cap = new_len.saturating_mul(2).min(max_bytes).max(new_len);
            buf.reserve_exact(target_cap - buf.len());
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

/// Decode a bounded entity body as text using `reqwest`'s `charset`-enabled decoding contract:
/// parse `Content-Type` with `mime::Mime`, resolve `charset` via `Encoding::for_label` with
/// `UTF_8` fallback, and decode with BOM sniffing/stripping and `U+FFFD` replacement.
///
/// Reuses `bytes` in place without copying when decoding UTF-8 without a leading BOM.
fn decode_bounded_text(bytes: Vec<u8>, content_type: Option<&HeaderValue>) -> String {
    let parsed_ct = content_type
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Mime>().ok());
    let encoding_name = parsed_ct
        .as_ref()
        .and_then(|mime| {
            mime.get_param(mime::CHARSET)
                .map(|charset| charset.as_str())
        })
        .unwrap_or("utf-8");
    let encoding = Encoding::for_label(encoding_name.as_bytes()).unwrap_or(UTF_8);

    let has_bom = bytes.starts_with(b"\xEF\xBB\xBF")
        || bytes.starts_with(b"\xFE\xFF")
        || bytes.starts_with(b"\xFF\xFE");

    let bytes = if encoding == UTF_8 && !has_bom {
        match String::from_utf8(bytes) {
            Ok(text) => return text,
            Err(err) => err.into_bytes(),
        }
    } else {
        bytes
    };

    let (text, _, _) = encoding.decode(&bytes);
    text.into_owned()
}

#[cfg(test)]
mod tests {
    use super::HttpFetcher;
    use crate::middleware::FetchRequest;

    #[test]
    fn public_constructor_remains_available() {
        let fetcher = HttpFetcher::new(reqwest::Client::new(), "test-agent");

        assert_eq!(fetcher.policy.concurrency(), 8);
    }

    #[tokio::test]
    async fn proxy_clients_are_cached_by_url() {
        let fetcher = HttpFetcher::new(reqwest::Client::new(), "test-agent");
        let mut request = FetchRequest::new("https://example.com", 0);
        request.proxy = Some("http://127.0.0.1:8080".to_string());

        let (first, second) =
            tokio::join!(fetcher.client_for(&request), fetcher.client_for(&request));

        assert!(first.is_ok());
        assert!(second.is_ok());
        assert_eq!(fetcher.proxy_clients.read().await.len(), 1);
    }
}
