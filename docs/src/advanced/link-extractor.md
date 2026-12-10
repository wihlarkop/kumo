# Link Extractor

`LinkExtractor` collects, filters, and deduplicates crawlable HTTP(S) links from a response. Use it in `parse()` to build the follow list instead of writing CSS queries by hand.

## Basic Usage

```rust
let links = LinkExtractor::new()
    .extract(&response);

Output::new().follow_many(links)
```

By default, links are collected from `<a href>` and `<area href>`.

On unreleased `main` (targeting `kumo 0.6.0`), `extract()` keeps only valid absolute `http://` and `https://` URLs:

- Non-HTTP(S) schemes such as `mailto:`, `tel:`, `javascript:`, `data:`, and `ftp:` are excluded.
- Valid absolute `http://` or `https://` `href` values are accepted even if `response.url()` is invalid or cannot act as a base URL.
- Relative `href` values require a valid resolvable base URL.

## Filtering

```rust
let links = LinkExtractor::new()
    .allow_domains(&["example.com"])       // stay on-site (subdomains included)
    .allow(r"catalogue/\d+")               // only product pages
    .deny(r"\.(pdf|zip|exe)$")             // skip file downloads
    .restrict_css("nav.pagination")        // only links inside pagination nav
    .canonicalize(true)                    // collapse /page#s1 and /page#s2 → /page
    .extract(&response);
```

### Filter Logic (Unreleased `main` / Candidate `0.6.0`)

- **Group combination:** `allow_domains` and `allow` are **AND-ed** when both are non-empty — a URL passes only if it matches **both** groups.
- **Within a group:** Multiple `allow` patterns are **OR-ed** with each other, and multiple `allow_domains` entries are **OR-ed** with each other. An empty group imposes no restriction.
- **Deny rules:** `deny_domains` and `deny` remain **OR-ed** — a URL is dropped if any `deny` regex or `deny_domains` entry matches, overriding `allow` and `allow_domains`.
- **Domain matching:** Both `allow_domains` and `deny_domains` normalize DNS domains (IDNA/Punycode, ASCII case-insensitivity, single leading/trailing dot handling, label boundary matching) and match IPv4/IPv6 literals by exact address, aligned with `Spider::allowed_domains`.
- **Scope (`restrict_css`):** When unset, extraction scans the full document. When set, extraction scans only the **first** element matching the selector; an empty, invalid, or unmatched `restrict_css` selector returns no links (`vec![]`).
- **Canonicalization:** `canonicalize` defaults to `false`. When `canonicalize(true)` is enabled, `#fragment` is stripped before `allow` / `deny` filters and deduplication run.

### Published `0.5.0` vs. Unreleased `main` (`v0.6.0` Migration)

If you are upgrading from published `kumo 0.5.0` to unreleased `main` (candidate `v0.6.0`), note these compatibility changes:

| Behavior | Published `kumo 0.5.0` | Unreleased `main` (Candidate `v0.6.0`) | Migration Note |
|---|---|---|---|
| `allow` + `allow_domains` | **OR-ed** (either match passed) | **AND-ed** between non-empty groups; **OR-ed** within each group | If you intentionally wanted a union of a domain and an external URL pattern, express both in `allow(...)` or run separate `LinkExtractor` calls. Existing configurations combining `.allow_domains(...)` and `.allow(...)` to constrain both host and path now enforce both. |
| Empty / invalid / unmatched `restrict_css` | Silently fell back to extracting from the **full document** | Returns **no links** (`vec![]`) | No action needed unless code relied on full-page fallback when a scoped container was absent. |
| Non-HTTP(S) schemes & invalid base | Accepted non-HTTP(S) schemes (`mailto:`, `javascript:`, etc.) and raw unresolved `urljoin` strings | Outputs only valid absolute `http://` and `https://` URLs (valid absolute `http(s)` `href`s survive an invalid base; relative `href`s require a valid base) | If you need `mailto:` or `tel:` links, extract those attributes directly with `res.css(...)`. |
| Domain normalization | Case-sensitive substring suffix check without IDNA, dot normalization, or bare IPv6 handling | Case-insensitive DNS/IDNA/dot boundary normalization and exact IPv4/IPv6 equality | Invalid domain entries in `allow_domains` no longer match; `allow_domains(&[])` remains neutral. |
| Empty or invalid `tags` / `attrs` | Could panic via `.unwrap()` on empty/invalid generated CSS selectors | Safely returns no links (`vec![]`) | Fixed prior to `0.6.0` (unreleased `main` `#177`). |

## Custom Tags and Attributes

```rust
LinkExtractor::new()
    .tags(&["a", "link"])           // include <link> tags
    .attrs(&["href", "data-href"])  // also extract data-href attributes
    .extract(&response)
```

## Full Example

```rust
async fn parse(&self, res: &Response) -> Result<Output<Self::Item>, KumoError> {
    let items: Vec<Product> = res.css(".product").iter().map(|el| Product {
        name:  el.css("h2").first().map(|e| e.text()).unwrap_or_default(),
        price: el.css(".price").first().map(|e| e.text()).unwrap_or_default(),
    }).collect();

    let links = LinkExtractor::new()
        .allow_domains(&["books.toscrape.com"])
        .allow(r"catalogue/")
        .deny(r"catalogue/page-1\.html")
        .extract(res);

    Ok(Output::new().items(items).follow_many(links))
}
```
