# kumo-derive

[![Crates.io](https://img.shields.io/crates/v/kumo-derive.svg)](https://crates.io/crates/kumo-derive)
[![docs.rs](https://docs.rs/kumo-derive/badge.svg)](https://docs.rs/kumo-derive)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/wihlarkop/kumo/blob/main/LICENSE)

Typed extraction for [Kumo](https://github.com/wihlarkop/kumo). Define a Rust struct with `#[derive(Extract)]` and annotate its fields with CSS selectors, attributes, regexes or optional LLM fallback.

This procedural macro is used through Kumo's `derive` feature rather than as a direct dependency.

## Installation

The `kumo-derive 0.2` line is paired with Kumo 0.6. Use this registry recipe once core `0.6.0` is available on [crates.io](https://crates.io/crates/kumo):

```toml
[dependencies]
kumo = { version = "0.6", features = ["derive"] }
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
# Keep async-trait if you implement Spider with its attribute:
async-trait = "0.1"
```

Before core publication, replace the Kumo dependency with:

```toml
kumo = { path = "/path/to/kumo", features = ["derive"] }
```

Generated code in derive 0.2 uses `kumo::__private`, so neither `async-trait` nor `serde_json` is needed as a direct dependency for the macro itself. Keep any dependencies that your application uses directly.

Standalone derive declares Rust 1.85; Kumo consumers need Rust 1.94 or newer (1.98 for optional stealth). See [scoped QA evidence](https://github.com/wihlarkop/kumo/pull/216#issuecomment-7675466928) and the [feature guide](https://kumo.wihlarkop.com/feature-flags/).

## Usage

With the 0.2 macro, fields can be strings, numeric scalars, booleans, optional values, vectors and nested extraction structs.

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

Nested structs in derive 0.2 use only `css` on the outer field. Put `attr`, `re`, `default`,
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

| Type | Behavior in derive 0.2 |
| --- | --- |
| `String` | Empty string when a match is missing |
| Numeric scalars | `FromStr` parsing; missing or invalid values return `KumoError` |
| `bool` | Parses `true` or `false` |
| `Option<T>` | `None` when not found; parses present values |
| `Vec<T>` | Collects all selector matches and parses each value |
| Nested `Extract` structs | Extract from matching sub-elements; optional and vector forms supported |

Supported numeric types include `i8`–`i128`, `u8`–`u128`, `isize`, `usize`, `f32` and `f64`. Other field types produce a compile error; use manual extraction for dates or custom types.

Types may use Rust prelude spelling or canonical `std`, `core` and `alloc` paths. Custom paths and nested containers such as `Option<Vec<T>>` are not supported, except for nested structs implementing `Extract`. LLM fallback is forbidden on vectors or fields with `default`; fallback chains are not supported.

## Compatibility with earlier releases

Kumo 0.5.0 uses derive 0.1.3, which supports `String` and `Option<String>`. Its macro expansions need direct `async-trait`, and LLM fallback needs direct `serde_json`. Keep the version-specific [0.1.3 README](https://github.com/wihlarkop/kumo/blob/kumo-derive-v0.1.3/kumo-derive/README.md) for older consumers. Do not combine the 0.2 macro with a 0.5 core.

## Learn more

[Derive guide](https://kumo.wihlarkop.com/derive/) · [Kumo documentation](https://kumo.wihlarkop.com) · [Examples](https://github.com/wihlarkop/kumo/tree/main/examples)

## License

[MIT](https://github.com/wihlarkop/kumo/blob/main/LICENSE).
