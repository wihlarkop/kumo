use super::{
    SitemapEntry, SitemapSpider,
    parser::{SitemapDocument, is_valid_http_url},
};
use crate::{
    error::KumoError,
    extract::Response,
    spider::{Output, Spider},
};

#[async_trait::async_trait]
impl Spider for SitemapSpider {
    type Item = SitemapEntry;

    fn name(&self) -> &str {
        "sitemap"
    }

    fn start_urls(&self) -> Vec<String> {
        vec![self.sitemap_url.clone()]
    }

    async fn parse(&self, response: &Response) -> Result<Output<Self::Item>, KumoError> {
        let Some(body) = response.text() else {
            return Ok(Output::new());
        };

        let mut output = Output::new();

        if is_robots_response(response, body) {
            for url in sitemap_urls_from_robots(body) {
                output = output.follow(url);
            }
            return Ok(output);
        }

        if !may_be_sitemap_xml(response) {
            return Ok(output);
        }

        match Self::parse_sitemap(body) {
            SitemapDocument::SitemapIndex(urls) => {
                for url in urls {
                    output = output.follow(url);
                }
            }
            SitemapDocument::Urlset(entries) => {
                for entry in entries {
                    let passes = self
                        .filter_url
                        .as_ref()
                        .map(|f| f(&entry.loc))
                        .unwrap_or(true);
                    if passes && entry.loc != self.sitemap_url {
                        output = output.follow(entry.loc.clone()).item(entry);
                    }
                }
            }
            SitemapDocument::Invalid => {}
        }

        Ok(output)
    }
}

fn mime_essence(response: &Response) -> Option<&str> {
    let value = response.headers().get(reqwest::header::CONTENT_TYPE)?;
    let bytes = value.as_bytes().split(|&b| b == b';').next()?;
    let essence = std::str::from_utf8(bytes).ok()?.trim_ascii();
    (!essence.is_empty()).then_some(essence)
}

fn is_robots_url(raw_url: &str) -> bool {
    if let Ok(parsed) = url::Url::parse(raw_url) {
        return parsed.path() == "/robots.txt";
    }
    raw_url.trim_end_matches('/').ends_with("/robots.txt")
}

fn is_robots_response(response: &Response, body: &str) -> bool {
    if let Some(essence) = mime_essence(response)
        && !essence.eq_ignore_ascii_case("text/plain")
    {
        return false;
    }

    if !is_robots_url(response.url()) {
        return false;
    }

    let trimmed = body.strip_prefix('\u{FEFF}').unwrap_or(body).trim_start();
    if trimmed.starts_with('<') {
        return false;
    }

    trimmed.lines().any(|line| {
        let directive = line.split('#').next().unwrap_or("").trim();
        let Some((key, _)) = directive.split_once(':') else {
            return false;
        };
        let key = key.trim();
        key.eq_ignore_ascii_case("user-agent") || key.eq_ignore_ascii_case("sitemap")
    })
}

fn may_be_sitemap_xml(response: &Response) -> bool {
    let Some(essence) = mime_essence(response) else {
        return true;
    };
    let Some((mime_type, subtype)) = essence.split_once('/') else {
        return false;
    };
    if mime_type.eq_ignore_ascii_case("text")
        && (subtype.eq_ignore_ascii_case("xml") || subtype.eq_ignore_ascii_case("plain"))
    {
        return true;
    }
    if mime_type.eq_ignore_ascii_case("application") && subtype.eq_ignore_ascii_case("xml") {
        return true;
    }
    if subtype.eq_ignore_ascii_case("xhtml+xml") {
        return false;
    }
    subtype.rsplit_once('+').is_some_and(|(base, suffix)| {
        !base.is_empty() && !base.ends_with('+') && suffix.eq_ignore_ascii_case("xml")
    })
}

fn sitemap_urls_from_robots(body: &str) -> impl Iterator<Item = String> + '_ {
    body.strip_prefix('\u{FEFF}')
        .unwrap_or(body)
        .lines()
        .filter_map(|line| {
            let directive = line.split('#').next().unwrap_or("").trim();
            let (key, value) = directive.split_once(':')?;
            if !key.trim().eq_ignore_ascii_case("sitemap") {
                return None;
            }
            let url = value.trim();
            is_valid_http_url(url).then(|| url.to_string())
        })
}
