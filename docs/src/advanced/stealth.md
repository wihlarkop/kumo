# Stealth Mode

The `stealth` feature replaces the default `reqwest` HTTP client with `wreq`, which spoofs TLS fingerprints and HTTP/2 settings to mimic real browsers. Combined with `BrowserConfig::stealth()`, it also patches JavaScript APIs (navigator, plugins, webGL) that bot-detection systems probe.

!!! warning "Toolchain, MSRV, & published `0.5.0` yanked dependency notice"
    - **Core vs. `stealth` MSRV:** Core Kumo declares `rust-version = "1.94"` (locked minimal core and representative path consumers passed on exact Rust 1.94.0 in #216). On `main` (unreleased), enabling the optional `stealth` feature targets **Rust 1.98 or newer** (verified for the locked stealth+browser graph in #216) because `wreq 0.16.5` and `wreq-util 0.2.1` declare `rust-version = "1.98"`. Cargo's package-level `rust-version` cannot express a feature-specific MSRV, so downstream consumers enabling `stealth` on `main` must use Rust 1.98+.
    - **Published `kumo 0.5.0` vs. `main` (`Cargo.toml` vs. `Cargo.lock`):** In published `kumo 0.5.0` (`kumo-v0.5.0`), the manifest specifies `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"` (and the `kumo-v0.5.0` repository `Cargo.lock` locked `wreq 5.3.0` and `GPL-3.0` `wreq-util 2.2.6`). All compatible `wreq 5.x` and `wreq-util 2.x` releases are now **yanked** on crates.io. Because [Cargo's dependency resolver refuses to select yanked versions](https://doc.rust-lang.org/cargo/reference/resolver.html#yanked-versions) unless they are already pinned in an existing `Cargo.lock`, a fresh downstream project cannot resolve `kumo = { version = "0.5", features = ["stealth"] }` from crates.io.

!!! warning "Build requirements"
    The `stealth` feature compiles BoringSSL (`btls-sys`) from source. You need **cmake** and **nasm** on your build machine:

    - Ubuntu/Debian: `sudo apt install cmake nasm`
    - macOS: `brew install cmake nasm`
    - Windows: install via [cmake.org](https://cmake.org/download/) and [nasm.us](https://www.nasm.us/)

!!! note "Optional dependency status (`main`)"
    On `main` (unreleased), Kumo's `stealth` feature uses non-yanked `wreq = "^0.16.5"` (`0.16.5` in `Cargo.lock`, `Apache-2.0`) for TLS/HTTP2 browser fingerprint emulation and `wreq-util = "^0.2.1"` (`0.2.1` in `Cargo.lock`, `Apache-2.0`) for named browser profiles such as Chrome 131, Firefox 128, Safari 18, and Edge 127. Keep `stealth` behind an explicit feature flag and prefer the standard HTTP or browser fetchers unless you specifically need TLS fingerprint emulation.

## Installation _(unreleased `main` / source checkout)_

Because published `kumo 0.5.0` requires yanked `wreq = "^5.3.0"` and `wreq-util = "^2.2.6"`, fresh downstream installations cannot enable `features = ["stealth"]` from crates.io `0.5.0` (only pre-existing lockfiles that already pinned those versions before they were yanked can continue using them).

Until a new crates.io release is published after stabilization QA, `stealth` requires working in a local checkout of `main` (for example `cargo run --example stealth --features stealth`) or using a local candidate checkout on **Rust 1.98+** (the locked stealth+browser combination passed hosted QA #216; registry-backed consumers remain pending):

```toml
# Unreleased candidate checkout (requires Rust >= 1.98, cmake, and nasm):
[dependencies]
kumo = { path = "/path/to/your/kumo-checkout", features = ["stealth"] }
```

Replace `/path/to/your/kumo-checkout` with the path to your local reviewed candidate checkout. The candidate is unpublished; registry-backed package acceptance remains pending.\n\n## Migration Notes

Kumo 0.3.14 migrated the optional `stealth` fetcher from `rquest` to `wreq`
because the previously locked `rquest` version was yanked, and `main` (unreleased)
migrates `stealth` from the legacy yanked `wreq ^5.3.0` / `GPL-3.0`
`wreq-util ^2.2.6` requirements to non-yanked `wreq ^0.16.5` / `wreq-util ^0.2.1` (`Apache-2.0`). The
public Kumo API is unchanged: keep using `StealthHttpFetcher`, `StealthProfile`,
or `CrawlEngine::builder().stealth(...)` as before. Runtime TLS/HTTP2
fingerprints come from `wreq` and `wreq-util`, so validate stealth behavior
against your target sites after upgrading. Downstream consumers enabling
`stealth` on `main` must use Rust 1.98 or newer while core Kumo continues to declare
`rust-version = "1.94"`.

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

