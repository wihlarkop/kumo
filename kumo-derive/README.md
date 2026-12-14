# kumo-derive

Procedural macro crate for [kumo](https://github.com/wihlarkop/kumo) — generates [`Extract`] implementations from `#[extract(...)]` field annotations.

> This crate is an implementation detail of `kumo`. Do not depend on `kumo-derive` directly — enable the `derive` feature flag on `kumo` instead.

## Version & Compatibility Status

- **Latest published crates.io release:** `kumo 0.5.0` with `kumo-derive 0.1.3`.
  - Supports `String` and `Option<String>` fields.
  - Macro expansion emits `::async_trait::async_trait` and (for `llm_fallback`) `::serde_json::*`, so published `0.5.0` consumers must keep `async-trait` (and `serde_json` when using `llm_fallback`) in direct `[dependencies]`.
- **Unreleased `main` (planned coordinated `kumo 0.6.0` / `kumo-derive 0.2.0` release):**
  - Adds numeric scalars, `bool`, `Vec<T>`, and nested `Extract` structs.
  - Macro expansion now routes `async_trait` and `serde_json` through `::kumo::__private` ([#189](https://github.com/wihlarkop/kumo/pull/189)), so `#[derive(Extract)]` no longer requires `serde_json` in direct `[dependencies]`.
  - The candidate expands through `kumo::__private`; generated code requires neither a direct `async-trait` dependency nor a direct `serde_json` dependency. Keep dependencies used in your own code, including `async-trait` for an explicit `#[async_trait::async_trait]` on `impl Spider`. Derive builds standalone on Rust 1.85, while a Kumo core consumer needs Rust 1.94 or newer.
  - [hosted QA #216](https://github.com/wihlarkop/kumo/pull/216#issuecomment-7675466928) verified Rust 1.94.0 for locked core and representative path consumers, 1.85.0 for standalone derive, and 1.98.0 for locked stealth+browser on the pre-versioned source. [Windows QA](https://github.com/wihlarkop/kumo/issues/137#issuecomment-7673683241) exercised typed derive fallback and object_store 0.14 interoperability in path consumers. Versioned packages and untested feature combinations remain pending.

## Installation

For candidate examples below, replace `/path/to/your/kumo-checkout` with the path to your local reviewed candidate checkout. The candidate is not yet available from crates.io.

### Published `kumo 0.5.0` (`kumo-derive 0.1.3`)

```toml
[dependencies]
kumo = { version = "0.5", features = ["derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
# Required on published kumo 0.5.0 when using #[extract(llm_fallback = "...")]:
# serde_json = "1"
```

### Unreleased candidate checkout (Planned `kumo 0.6.0` / `kumo-derive 0.2.0`)

```toml
[dependencies]
kumo = { path = "/path/to/your/kumo-checkout", features = ["derive"] }
async-trait = "0.1" # needed if your crate implements `#[async_trait::async_trait] impl Spider`
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

## Usage

### Published `kumo 0.5.0` (`kumo-derive 0.1.3`)

In published `0.5.0`, annotated fields use `String` or `Option<String>`:

```rust
use kumo::prelude::*;
use serde::Serialize;

#[derive(Extract, Serialize)]
struct BookSummary {
    #[extract(css = "h3 a", attr = "title")]
    title: String,

    #[extract(css = ".price_color", re = r"[\d.]+")]
    price: String,

    #[extract(css = "h3 a", attr = "href")]
    href: Option<String>,
}
```

### Unreleased `main` (Planned `kumo-derive 0.2.0`)

On `main`, `#[derive(Extract)]` also supports numeric scalars, `bool`, `Vec<T>`, and nested `Extract` structs:

```rust
use kumo::prelude::*;
use serde::Serialize;

#[derive(Extract, Serialize)]
struct Book {
    #[extract(css = "h3 a", attr = "title")]
    title: String,

    #[extract(css = ".price_color", re = r"[\d.]+")]
    price: f64,

    #[extract(css = "h3 a", attr = "href")]
    href: Option<String>,

    #[extract(css = ".tag")]
    tags: Vec<String>,
}
```

Call `extract_from` in your spider:

```rust
async fn parse(&self, res: &Response) -> Result<Output<Self::Item>, KumoError> {
    let mut books = Vec::new();
    for el in res.css("article.product_pod").iter() {
        books.push(Book::extract_from(el, None).await?);
    }
    Ok(Output::new().items(books))
}
```

## Supported attributes

| Attribute | Example | Description |
|---|---|---|
| `css` | `css = "h1.title"` | **Required.** CSS selector to match the element. |
| `attr` | `attr = "href"` | Read an HTML attribute instead of text content. |
| `re` | `re = r"\d+"` | Apply a regex and return the first match / capture group 1. |
| `text` | `text` | Explicit text extraction (default; can be omitted). |
| `default` | `default = "N/A"` | Fallback value for required scalar fields when the selector returns empty. Ignored for `Option<T>` and `Vec<T>`. |
| `transform` | `transform = "trim"` | Apply a named transform after extraction. Values: `trim`, `lowercase`, `uppercase`. Compile error if unknown. |
| `llm_fallback` | `llm_fallback = "the price"` | Fall back to an LLM when the selector returns empty. Single-value fields only; forbidden on `Vec<T>` and cannot be combined with `default`. Requires an LLM provider feature (`claude`, `openai`, etc.) and passing a client to `extract_from`. |
| `llm_fallback` (bare) | `llm_fallback` | Same as above, using the field name as the extraction hint. |

Nested structs (unreleased `main`) use only `css` on the outer field. Put `attr`, `re`, `default`,
`transform`, and `llm_fallback` on the nested struct's own fields:

```rust
#[derive(Extract, Serialize)]
struct Seller {
    #[extract(css = ".seller-name", transform = "trim")]
    name: String,
}

#[derive(Extract, Serialize)]
struct Product {
    #[extract(css = ".seller")]
    seller: Seller,

    #[extract(css = ".backup-seller")]
    backup: Option<Seller>,

    #[extract(css = ".seller")]
    sellers: Vec<Seller>,
}
```

## Field types

- **Published `kumo 0.5.0` (`kumo-derive 0.1.3`):** `String` (`unwrap_or_default()`) and `Option<String>` (`None` when not found).
- **Unreleased `main` (planned `kumo-derive 0.2.0`):**
  - `String` — uses `unwrap_or_default()` on missing matches (empty string when not found)
  - Numeric scalars (`i8`..`i128`, `isize`, `u8`..`u128`, `usize`, `f32`, `f64`) — parses the extracted string with `FromStr`; missing or invalid values return `KumoError`
  - `bool` — parses `true` or `false` with `FromStr`
  - `Option<T>` — stays as `None` when not found and parses when present
  - `Vec<T>` — collects all selector matches and parses each value
  - Nested `Extract` structs, `Option<Nested>`, and `Vec<Nested>` — extract from matching sub-elements

Other field types produce a compile error. Use manual extraction when a field needs parsing
into dates or custom types.

Types may use their Rust prelude spelling or canonical `std`, `core`, and
`alloc` paths. Custom paths and nested containers such as `Option<Vec<T>>` are
not supported, except for nested struct types that implement `Extract`.
`llm_fallback` is forbidden on `Vec<T>` and cannot be combined with `default`;
fallback chains are not supported.

## License

MIT
