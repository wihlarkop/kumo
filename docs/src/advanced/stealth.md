# Stealth Mode

The `stealth` feature replaces the default `reqwest` HTTP client with `wreq`, which spoofs TLS fingerprints and HTTP/2 settings to mimic real browsers. Combined with `BrowserConfig::stealth()`, it also patches JavaScript APIs (navigator, plugins, webGL) that bot-detection systems probe.

!!! warning "Toolchain & MSRV requirement"
    Core Kumo supports Rust **1.94** (`rust-version = "1.94"`). On `main` (for
    the next release), enabling the optional `stealth` feature targets Rust
    **1.98 or newer** (pending final verification) because `wreq 0.16.5` and
    `wreq-util 0.2.1` declare `rust-version = "1.98"`. Cargo's package-level
    `rust-version` cannot express a feature-specific MSRV, so downstream
    consumers enabling `stealth` on `main` must build with Rust 1.98+.
    Published `kumo 0.5.0` on crates.io still locks legacy yanked `wreq 5.3.0`
    and `GPL-3.0` `wreq-util 2.2.6`.

!!! warning "Build requirements"
    The `stealth` feature compiles BoringSSL (`btls-sys`) from source. You need **cmake** and **nasm** on your build machine:

    - Ubuntu/Debian: `sudo apt install cmake nasm`
    - macOS: `brew install cmake nasm`
    - Windows: install via [cmake.org](https://cmake.org/download/) and [nasm.us](https://www.nasm.us/)

!!! note "Optional dependency status"
    Kumo's `stealth` feature uses `wreq 0.16.5` (`Apache-2.0`) for TLS/HTTP2
    browser fingerprint emulation and `wreq-util 0.2.1` (`Apache-2.0`) for named
    browser profiles such as Chrome 131, Firefox 128, Safari 18, and Edge 127.
    Keep `stealth` behind an explicit feature flag and prefer the standard HTTP
    or browser fetchers unless you specifically need TLS fingerprint emulation.

## Installation

```toml
kumo = { version = "0.5", features = ["stealth"] }
```

## Migration Notes

Kumo 0.3.14 migrated the optional `stealth` fetcher from `rquest` to `wreq`
because the previously locked `rquest` version was yanked, and the next release
migrates `stealth` from the legacy yanked `wreq 5.3.0` / `GPL-3.0`
`wreq-util 2.2.6` pair to `wreq 0.16.5` / `wreq-util 0.2.1` (`Apache-2.0`). The
public Kumo API is unchanged: keep using `StealthHttpFetcher`, `StealthProfile`,
or `CrawlEngine::builder().stealth(...)` as before. Runtime TLS/HTTP2
fingerprints come from `wreq` and `wreq-util`, so validate stealth behavior
against your target sites after upgrading. Downstream consumers enabling
`stealth` must use Rust 1.98 or newer while core Kumo continues to target Rust
1.94.

## HTTP-Level Stealth

`StealthHttpFetcher` sends requests with a realistic TLS ClientHello and HTTP/2 SETTINGS frame:

```rust
use kumo::prelude::*;

CrawlEngine::builder()
    .stealth(StealthProfile::Chrome131)   // spoof Chrome 131 TLS/H2 fingerprint
    .run(MySpider)
    .await?;
```

Available profiles:

| Profile | Mimics |
|---------|--------|
| `StealthProfile::Chrome131` | Chrome 131 on Windows 10 |
| `StealthProfile::Firefox128` | Firefox 128 LTS |
| `StealthProfile::Safari18` | Safari 18 on macOS Sequoia |
| `StealthProfile::Edge127` | Microsoft Edge 127 |

## Browser-Level Stealth

`BrowserConfig::stealth()` injects JavaScript anti-detection patches and only
requires the `browser` feature (it does **not** require `stealth` or BoringSSL):

```toml
kumo = { version = "0.5", features = ["browser"] }
```

Combine `features = ["stealth", "browser"]` only if you want both HTTP-level
TLS/HTTP2 fingerprint emulation and browser JavaScript stealth patches.

```rust
CrawlEngine::builder()
    .browser(
        BrowserConfig::headless()
            .stealth()       // patch navigator, plugins, webGL, etc.
    )
    .run(MySpider)
    .await?;
```

## When to Use Stealth

Use stealth when the target site:

- Returns 403 or CAPTCHA to requests with non-browser TLS fingerprints (common with Cloudflare, Akamai, PerimeterX)
- Checks `navigator.webdriver` or `navigator.plugins` in JavaScript

For most sites, standard HTTP with a realistic User-Agent header is sufficient. Stealth adds significant build time and is only needed for bot-detection-hardened sites.

