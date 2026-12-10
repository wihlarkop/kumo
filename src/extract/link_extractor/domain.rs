#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NormalizedHostRef<'a> {
    Domain(&'a str),
    Ipv4(std::net::Ipv4Addr),
    Ipv6(std::net::Ipv6Addr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NormalizedHost {
    Domain(String),
    Ipv4(std::net::Ipv4Addr),
    Ipv6(std::net::Ipv6Addr),
}

impl NormalizedHost {
    fn as_ref(&self) -> NormalizedHostRef<'_> {
        match self {
            Self::Domain(domain) => NormalizedHostRef::Domain(domain),
            Self::Ipv4(addr) => NormalizedHostRef::Ipv4(*addr),
            Self::Ipv6(addr) => NormalizedHostRef::Ipv6(*addr),
        }
    }
}

fn normalize_dns_domain(domain: &str) -> Option<&str> {
    // Strip at most one trailing FQDN root dot (e.g. `example.com.` -> `example.com`).
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    if domain.is_empty() {
        return None;
    }

    // Every DNS label must be non-empty and contain only valid ASCII hostname
    // characters after IDNA ToASCII normalization. This rejects leading dots,
    // double dots (`..`), wildcards (`*`), and non-hostname characters.
    let valid_labels = domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    });

    valid_labels.then_some(domain)
}

/// Normalize the host of a parsed URL using `#118` DNS/IDNA/IP semantics.
pub(super) fn normalize_candidate_host(url: &url::Url) -> Option<NormalizedHostRef<'_>> {
    match url.host()? {
        url::Host::Domain(domain) => normalize_dns_domain(domain).map(NormalizedHostRef::Domain),
        url::Host::Ipv4(addr) => Some(NormalizedHostRef::Ipv4(addr)),
        url::Host::Ipv6(addr) => Some(NormalizedHostRef::Ipv6(addr)),
    }
}

/// Parse and normalize an `allow_domains` / `deny_domains` entry using `#118` semantics.
pub(super) fn parse_domain_entry(raw: &str) -> Option<NormalizedHost> {
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }

    // Accept bare IPv6 literals (e.g. `::1`) in addition to bracketed `[::1]`
    // accepted by `url::Host::parse`.
    if let Ok(addr) = raw.parse::<std::net::Ipv6Addr>() {
        return Some(NormalizedHost::Ipv6(addr));
    }

    // Allow a single leading dot for DNS domains (e.g. `.example.com`), while
    // rejecting leading dots on IP literals or multiple leading dots.
    let (had_leading_dot, candidate) = match raw.strip_prefix('.') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if candidate.is_empty() {
        return None;
    }

    match url::Host::parse(candidate).ok()? {
        url::Host::Domain(domain) => {
            normalize_dns_domain(&domain).map(|d| NormalizedHost::Domain(d.to_string()))
        }
        url::Host::Ipv4(addr) => {
            // Require standard dotted-quad IPv4 literals without leading or
            // trailing dots so abbreviated numeric strings like `"1.1"` or
            // `"0.1"` are rejected instead of expanding to IPv4 addresses.
            if had_leading_dot || candidate.parse::<std::net::Ipv4Addr>().ok() != Some(addr) {
                return None;
            }
            Some(NormalizedHost::Ipv4(addr))
        }
        url::Host::Ipv6(addr) => {
            if had_leading_dot {
                return None;
            }
            Some(NormalizedHost::Ipv6(addr))
        }
    }
}

fn domain_matches_boundary(candidate: &str, target: &str) -> bool {
    if candidate.eq_ignore_ascii_case(target) {
        return true;
    }
    if candidate.len() <= target.len() {
        return false;
    }
    let split = candidate.len() - target.len();
    candidate.as_bytes()[split - 1] == b'.' && candidate[split..].eq_ignore_ascii_case(target)
}

fn host_matches_target(candidate: NormalizedHostRef<'_>, target: NormalizedHostRef<'_>) -> bool {
    match (candidate, target) {
        (NormalizedHostRef::Domain(cand), NormalizedHostRef::Domain(tgt)) => {
            domain_matches_boundary(cand, tgt)
        }
        (NormalizedHostRef::Ipv4(cand), NormalizedHostRef::Ipv4(tgt)) => cand == tgt,
        (NormalizedHostRef::Ipv6(cand), NormalizedHostRef::Ipv6(tgt)) => cand == tgt,
        _ => false,
    }
}

/// Returns `true` if `candidate` matches any normalized entry in `targets`.
pub(super) fn host_matches_any_domain(
    candidate: Option<NormalizedHostRef<'_>>,
    targets: &[NormalizedHost],
) -> bool {
    let Some(candidate) = candidate else {
        return false;
    };
    targets
        .iter()
        .any(|target| host_matches_target(candidate, target.as_ref()))
}
