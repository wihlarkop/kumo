use super::builder::LinkExtractor;
use super::domain::{host_matches_any_domain, normalize_candidate_host};
use crate::extract::Response;

impl LinkExtractor {
    /// Extract all valid HTTP(S) links from `response`, resolve relative URLs,
    /// apply filters, and deduplicate. Returns absolute URLs in document order.
    pub fn extract(&self, response: &Response) -> Vec<String> {
        if self.tags.is_empty() || self.attrs.is_empty() {
            return vec![];
        }

        let selector_str = self
            .tags
            .iter()
            .flat_map(|tag| self.attrs.iter().map(move |attr| format!("{tag}[{attr}]")))
            .collect::<Vec<_>>()
            .join(",");
        let Ok(href_sel) = scraper::Selector::parse(&selector_str) else {
            return vec![];
        };

        let Some(html) = response.text() else {
            return vec![];
        };
        let document = scraper::Html::parse_document(html);
        let base_url = url::Url::parse(response.url()).ok();

        let urls = match self.restrict_css.as_deref() {
            Some(css) => {
                let Some(scoped) = scope_html(&document, css) else {
                    return vec![];
                };
                let fragment = scraper::Html::parse_fragment(&scoped);
                self.extract_from_html(&fragment, &href_sel, base_url.as_ref())
            }
            None => self.extract_from_html(&document, &href_sel, base_url.as_ref()),
        };

        let mut seen = std::collections::HashSet::new();
        urls.into_iter()
            .map(|url| self.canonicalize_url(url))
            .filter(|url| self.allowed_by_filters(url))
            .map(|url| url.to_string())
            .filter(|url| seen.insert(url.clone()))
            .collect()
    }

    fn extract_from_html(
        &self,
        html: &scraper::Html,
        selector: &scraper::Selector,
        base_url: Option<&url::Url>,
    ) -> Vec<url::Url> {
        html.select(selector)
            .filter_map(|el| {
                self.attrs
                    .iter()
                    .find_map(|attr| el.value().attr(attr.as_str()))
            })
            .filter_map(|href| resolve_http_url(base_url, href))
            .collect()
    }

    fn canonicalize_url(&self, mut url: url::Url) -> url::Url {
        if self.canonicalize {
            url.set_fragment(None);
        }
        url
    }

    fn allowed_by_filters(&self, url: &url::Url) -> bool {
        let url_str = url.as_str();
        let candidate_host = if self.allow_domains_configured || !self.deny_domains.is_empty() {
            normalize_candidate_host(url)
        } else {
            None
        };

        if !self.deny_domains.is_empty()
            && host_matches_any_domain(candidate_host, &self.deny_domains)
        {
            return false;
        }
        if self.deny.iter().any(|r| r.is_match(url_str)) {
            return false;
        }

        let allow_regex_ok =
            self.allow.is_empty() || self.allow.iter().any(|r| r.is_match(url_str));
        let allow_domain_ok = !self.allow_domains_configured
            || host_matches_any_domain(candidate_host, &self.allow_domains);

        allow_regex_ok && allow_domain_ok
    }
}

fn scope_html(document: &scraper::Html, css: &str) -> Option<String> {
    if css.trim().is_empty() {
        return None;
    }
    let sel = scraper::Selector::parse(css).ok()?;
    document.select(&sel).next().map(|el| el.html())
}

fn resolve_http_url(base: Option<&url::Url>, href: &str) -> Option<url::Url> {
    // Valid absolute HTTP(S) hrefs succeed even when the response URL is invalid
    // or cannot serve as a base, while relative hrefs require a valid base.
    let resolved = match base {
        Some(base) => base.join(href).or_else(|_| url::Url::parse(href)).ok()?,
        None => url::Url::parse(href).ok()?,
    };
    is_valid_http_url(&resolved).then_some(resolved)
}

fn is_valid_http_url(url: &url::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.host_str().is_some_and(|host| !host.is_empty())
}
