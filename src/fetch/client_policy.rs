use std::time::Duration;

const DEFAULT_CONCURRENCY: usize = 8;
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub(crate) struct HttpClientPolicy {
    concurrency: usize,
    request_timeout: Option<Duration>,
    response_read_timeout: Option<Duration>,
    max_response_bytes: Option<usize>,
    user_agent: String,
    tcp_keepalive: Duration,
}

impl HttpClientPolicy {
    pub(crate) fn new(
        concurrency: usize,
        request_timeout: Option<Duration>,
        user_agent: impl Into<String>,
    ) -> Self {
        Self {
            concurrency: concurrency.max(1),
            request_timeout,
            response_read_timeout: None,
            max_response_bytes: None,
            user_agent: user_agent.into(),
            tcp_keepalive: DEFAULT_TCP_KEEPALIVE,
        }
    }

    pub(crate) fn default_for(user_agent: impl Into<String>) -> Self {
        Self::new(DEFAULT_CONCURRENCY, None, user_agent)
    }

    /// Configure an opt-in per-read idle timeout applied to both the primary
    /// `reqwest::Client` and lazily built per-proxy clients.
    ///
    /// `Duration::ZERO` is forwarded verbatim to `reqwest::ClientBuilder::read_timeout`
    /// without silent weakening or introducing a separate error variant. Because
    /// `RobotsCache` shares the primary `reqwest::Client`, this read timeout also
    /// applies to `robots.txt` fetches (which remain fail-open on timeout).
    pub(crate) fn with_response_read_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.response_read_timeout = timeout;
        self
    }

    /// Configure an opt-in cap on decoded HTTP response entity-body bytes.
    pub(crate) fn with_max_response_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.max_response_bytes = max_bytes;
        self
    }

    pub(crate) fn request_timeout(&self) -> Option<Duration> {
        self.request_timeout
    }

    pub(crate) fn managed_builder(&self) -> reqwest::ClientBuilder {
        // The engine owns the cumulative deadline. Reqwest still owns read-idle limits.
        let mut policy = self.clone();
        policy.request_timeout = None;
        policy
            .reqwest_builder()
            .redirect(super::redirect::capture_redirect())
    }

    pub(crate) fn max_response_bytes(&self) -> Option<usize> {
        self.max_response_bytes
    }

    #[cfg(test)]
    pub(crate) fn concurrency(&self) -> usize {
        self.concurrency
    }

    pub(crate) fn reqwest_builder(&self) -> reqwest::ClientBuilder {
        let mut builder = reqwest::Client::builder()
            .cookie_store(true)
            .user_agent(&self.user_agent)
            .pool_max_idle_per_host(self.concurrency)
            .tcp_keepalive(self.tcp_keepalive);

        if let Some(timeout) = self.request_timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(read_timeout) = self.response_read_timeout {
            builder = builder.read_timeout(read_timeout);
        }
        builder
    }

    #[cfg(feature = "stealth")]
    pub(crate) fn wreq_builder(&self, emulation: wreq_util::Profile) -> wreq::ClientBuilder {
        let builder = wreq::Client::builder()
            .emulation(emulation)
            .cookie_store(true)
            .pool_max_idle_per_host(self.concurrency)
            .tcp_keepalive(self.tcp_keepalive);

        if let Some(timeout) = self.request_timeout {
            builder.timeout(timeout)
        } else {
            builder
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HttpClientPolicy;
    use std::time::Duration;

    #[test]
    fn normalizes_zero_concurrency() {
        let policy = HttpClientPolicy::new(0, None, "test-agent");

        assert_eq!(policy.concurrency, 1);
    }

    #[test]
    fn retains_request_timeout() {
        let timeout = Duration::from_secs(15);
        let policy = HttpClientPolicy::new(4, Some(timeout), "test-agent");

        assert_eq!(policy.request_timeout, Some(timeout));
    }

    #[test]
    fn direct_fetcher_policy_uses_engine_defaults() {
        let policy = HttpClientPolicy::default_for("test-agent");

        assert_eq!(policy.concurrency, 8);
        assert_eq!(policy.request_timeout, None);
    }
}
