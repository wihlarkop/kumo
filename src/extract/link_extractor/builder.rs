use regex::Regex;

use super::domain::{NormalizedHost, parse_domain_entry};

/// Collects, filters, and deduplicates HTTP(S) hyperlinks from a [`Response`].
///
/// Eliminates the boilerplate `res.css("a").iter().filter_map(|el| el.attr("href"))...`
/// pattern that every spider writes manually.
///
/// [`Response`]: crate::extract::Response
///
/// # Example
/// ```rust,ignore
/// let links = LinkExtractor::new()
///     .allow_domains(&["example.com"])   // stay on-site
///     .allow(r"/product/\d+")            // only product pages
///     .deny(r"\.pdf$")                   // skip PDF links
///     .canonicalize(true)                // collapse /page#s1 and /page#s2 to /page
///     .extract(&response);
///
/// Output::new().follow_many(links)
/// ```
pub struct LinkExtractor {
    pub(super) allow: Vec<Regex>,
    pub(super) deny: Vec<Regex>,
    pub(super) restrict_css: Option<String>,
    pub(super) canonicalize: bool,
    pub(super) allow_domains: Vec<NormalizedHost>,
    pub(super) allow_domains_configured: bool,
    pub(super) deny_domains: Vec<NormalizedHost>,
    pub(super) tags: Vec<String>,
    pub(super) attrs: Vec<String>,
}

impl LinkExtractor {
    pub fn new() -> Self {
        Self {
            allow: vec![],
            deny: vec![],
            restrict_css: None,
            canonicalize: false,
            allow_domains: vec![],
            allow_domains_configured: false,
            deny_domains: vec![],
            tags: vec!["a".into(), "area".into()],
            attrs: vec!["href".into()],
        }
    }

    /// Only keep URLs matching this regex. Multiple calls are OR-ed together;
    /// when combined with [`allow_domains`](Self::allow_domains), both groups must match.
    /// Panics if `pattern` is not a valid regex.
    pub fn allow(mut self, pattern: &str) -> Self {
        self.allow.push(
            Regex::new(pattern)
                .unwrap_or_else(|e| panic!("invalid allow pattern '{pattern}': {e}")),
        );
        self
    }

    /// Drop URLs matching this regex. Multiple calls are OR-ed together and
    /// override `allow` / `allow_domains`.
    /// Panics if `pattern` is not a valid regex.
    pub fn deny(mut self, pattern: &str) -> Self {
        self.deny.push(
            Regex::new(pattern).unwrap_or_else(|e| panic!("invalid deny pattern '{pattern}': {e}")),
        );
        self
    }

    /// Limit link extraction to elements inside the first element matching `selector`.
    /// Returns no links if `selector` is empty, invalid, or matches no elements.
    pub fn restrict_css(mut self, selector: &str) -> Self {
        self.restrict_css = Some(selector.to_string());
        self
    }

    /// Strip URL fragments (`#section`) before filtering and deduplication so that
    /// `/page#s1` and `/page#s2` collapse to a single `/page` entry.
    /// Default: `false`.
    pub fn canonicalize(mut self, enabled: bool) -> Self {
        self.canonicalize = enabled;
        self
    }

    /// Only keep URLs whose host matches `domains` (exact or subdomain for DNS names,
    /// exact match for IPv4/IPv6 literals). Multiple entries are OR-ed together;
    /// when combined with [`allow`](Self::allow), both groups must match.
    ///
    /// Example: `allow_domains(&["example.com"])` accepts `example.com`
    /// and `www.example.com` but not `notexample.com`.
    pub fn allow_domains(mut self, domains: &[&str]) -> Self {
        if !domains.is_empty() {
            self.allow_domains_configured = true;
            self.allow_domains
                .extend(domains.iter().filter_map(|d| parse_domain_entry(d)));
        }
        self
    }

    /// Drop URLs whose host matches `domains` (exact or subdomain for DNS names,
    /// exact match for IPv4/IPv6 literals). Multiple entries are OR-ed together
    /// and override `allow` / `allow_domains`.
    pub fn deny_domains(mut self, domains: &[&str]) -> Self {
        self.deny_domains
            .extend(domains.iter().filter_map(|d| parse_domain_entry(d)));
        self
    }

    /// Set which HTML tags to extract links from.
    /// Default: `["a", "area"]`.
    pub fn tags(mut self, tags: &[&str]) -> Self {
        self.tags = tags.iter().map(|t| t.to_string()).collect();
        self
    }

    /// Set which HTML attributes are treated as link sources.
    /// Default: `["href"]`.
    pub fn attrs(mut self, attrs: &[&str]) -> Self {
        self.attrs = attrs.iter().map(|a| a.to_string()).collect();
        self
    }
}

impl Default for LinkExtractor {
    fn default() -> Self {
        Self::new()
    }
}
