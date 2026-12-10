use std::{sync::Arc, time::Duration};

use crate::{
    engine::USER_AGENT,
    error::KumoError,
    extract::Response,
    fetch::{
        FetchStatsSnapshot, Fetcher, client_policy::HttpClientPolicy, http::HttpFetcher,
        redirect::ManagedHttp,
    },
    robots::{ManagedRobots, RobotsCache},
};

#[cfg(feature = "browser")]
use crate::fetch::{BrowserConfig, BrowserFallbackConfig, BrowserFallbackFetcher, BrowserFetcher};

fn build_http_client(
    policy: &HttpClientPolicy,
    customize: Option<Box<dyn FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send>>,
) -> Result<reqwest::Client, KumoError> {
    let mut builder = policy.reqwest_builder();
    if let Some(f) = customize {
        builder = f(builder);
    }
    builder.build().map_err(KumoError::Fetch)
}

fn build_robots_cache(respect: bool, ttl: Duration) -> Option<Arc<RobotsCache>> {
    if respect {
        Some(Arc::new(RobotsCache::with_ttl(USER_AGENT, ttl)))
    } else {
        None
    }
}

fn wrap_with_cache(
    fetcher: Arc<dyn Fetcher>,
    cache_dir: Option<std::path::PathBuf>,
    cache_ttl: Option<Duration>,
) -> Result<Arc<dyn Fetcher>, KumoError> {
    if let Some(dir) = cache_dir {
        let mut cf = crate::fetch::CachingFetcher::new(ArcFetcher(fetcher), dir)?;
        if let Some(ttl) = cache_ttl {
            cf = cf.ttl(ttl);
        }
        Ok(Arc::new(cf))
    } else {
        Ok(fetcher)
    }
}

#[derive(Clone)]
pub(super) enum EngineFetcher {
    Managed(Arc<ManagedHttp>),
    Opaque(Arc<dyn Fetcher>),
}

impl EngineFetcher {
    pub(super) fn is_managed(&self) -> bool {
        matches!(self, Self::Managed(_))
    }
}

pub(super) struct EngineFetch {
    pub(super) fetcher: EngineFetcher,
    pub(super) client: reqwest::Client,
    pub(super) robots_cache: Option<Arc<RobotsCache>>,
}

#[allow(dead_code)]
pub(super) struct FetcherArgs {
    pub(super) fetcher_override: Option<Arc<dyn Fetcher>>,
    pub(super) customize:
        Option<Box<dyn FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send>>,
    pub(super) respect_robots: bool,
    pub(super) robots_ttl: Duration,
    pub(super) cache_dir: Option<std::path::PathBuf>,
    pub(super) cache_ttl: Option<Duration>,
    pub(super) client_policy: HttpClientPolicy,
    pub(super) concurrency: usize,
    #[cfg(feature = "stealth")]
    pub(super) stealth_profile: Option<crate::fetch::StealthProfile>,
    #[cfg(feature = "browser")]
    pub(super) browser: Option<BrowserConfig>,
    #[cfg(feature = "browser")]
    pub(super) browser_fallback: Option<BrowserFallbackConfig>,
}

pub(super) async fn build_fetcher(mut args: FetcherArgs) -> Result<EngineFetch, KumoError> {
    let managed = args.customize.is_none() && args.fetcher_override.is_none();
    #[cfg(feature = "stealth")]
    let managed = managed && args.stealth_profile.is_none();
    #[cfg(feature = "browser")]
    let managed = managed && args.browser.is_none() && args.browser_fallback.is_none();

    if managed {
        let client = args
            .client_policy
            .managed_builder()
            .build()
            .map_err(KumoError::Fetch)?;
        let robots = if args.respect_robots {
            let robots_client = args
                .client_policy
                .managed_builder()
                .cookie_store(false)
                .build()
                .map_err(KumoError::Fetch)?;
            Some(ManagedRobots::new(
                robots_client,
                USER_AGENT,
                args.robots_ttl,
            ))
        } else {
            None
        };
        // Legacy entries have neither a policy trace nor a compatible response
        // representation. Managed HTTP bypasses their namespace in both directions.
        let http = HttpFetcher::managed(client.clone(), args.client_policy);
        return Ok(EngineFetch {
            fetcher: EngineFetcher::Managed(Arc::new(ManagedHttp::new(http, robots))),
            client,
            robots_cache: None,
        });
    }

    let client = build_http_client(&args.client_policy, args.customize.take())?;
    let cache_dir = args.cache_dir.take();
    let cache_ttl = args.cache_ttl;
    let robots_cache = build_robots_cache(args.respect_robots, args.robots_ttl);
    let raw = build_opaque_fetcher(args, client.clone()).await?;
    Ok(EngineFetch {
        fetcher: EngineFetcher::Opaque(wrap_with_cache(raw, cache_dir, cache_ttl)?),
        client,
        robots_cache,
    })
}

async fn build_opaque_fetcher(
    args: FetcherArgs,
    client: reqwest::Client,
) -> Result<Arc<dyn Fetcher>, KumoError> {
    if let Some(f) = args.fetcher_override {
        return Ok(f);
    }

    #[cfg(feature = "browser")]
    if let Some(cfg) = args.browser {
        return Ok(Arc::new(
            BrowserFetcher::launch(cfg, args.concurrency).await?,
        ));
    }

    #[cfg(feature = "stealth")]
    let http_fetcher: Arc<dyn Fetcher> = if let Some(profile) = args.stealth_profile {
        Arc::new(crate::fetch::StealthHttpFetcher::with_policy(
            profile,
            args.client_policy,
        )?)
    } else {
        Arc::new(HttpFetcher::with_policy(client, args.client_policy))
    };

    #[cfg(not(feature = "stealth"))]
    let http_fetcher: Arc<dyn Fetcher> =
        Arc::new(HttpFetcher::with_policy(client, args.client_policy));

    #[cfg(feature = "browser")]
    if let Some(cfg) = args.browser_fallback {
        let (browser_cfg, should_fallback) = cfg.split();
        let browser = Arc::new(BrowserFetcher::launch(browser_cfg, args.concurrency).await?);
        return Ok(Arc::new(BrowserFallbackFetcher::from_parts(
            http_fetcher,
            browser,
            should_fallback,
        )));
    }

    Ok(http_fetcher)
}

struct ArcFetcher(Arc<dyn Fetcher>);

#[async_trait::async_trait]
impl Fetcher for ArcFetcher {
    async fn fetch(
        &self,
        request: &crate::middleware::FetchRequest,
    ) -> Result<Response, KumoError> {
        self.0.fetch(request).await
    }

    fn stats(&self) -> FetchStatsSnapshot {
        self.0.stats()
    }
}
