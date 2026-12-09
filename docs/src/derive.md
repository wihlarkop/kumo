---
description: Use #[derive(Extract)] from kumo-derive to generate CSS extraction code from struct field annotations — no boilerplate selectors.
---

# `#[derive(Extract)]`

`kumo-derive` is a companion proc-macro crate that generates an `Extract` implementation for your item structs. The main `kumo` prelude exports the derive macro as `Extract` to avoid colliding with the `Extract` trait it implements.

## Installation

```toml
[dependencies]
kumo = { version = "0.5", features = ["derive"] }
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }
# Required when using #[extract(llm_fallback = "...")] until #161 is resolved:
# serde_json = "1"
```

The `derive` feature on `kumo` pulls in the companion `kumo-derive` procedural-macro crate (`0.1.3` on crates.io) and re-exports the `Extract` derive macro through `kumo::prelude::*`. Do not depend on `kumo-derive` directly in your `Cargo.toml` — `kumo` and `kumo-derive` are versioned independently (`kumo 0.5.0` depends on `kumo-derive = "^0.1.3"`).

!!! warning "Published `0.5.0` (`kumo-derive 0.1.3`) vs. unreleased `main` & MSRV (#161)"
    - **Published on crates.io (`kumo 0.5.0` / `kumo-derive 0.1.3`):** supports `String` and `Option<String>` fields, plus `css`, `attr`, `re`, `text`, `default`, `transform`, and `llm_fallback`.
    - **Unreleased on `main`:** numeric scalar fields (`u32`, `f64`, etc.), `bool`, `Option<T>`, `Vec<T>`, and nested `Extract` structs (`Seller`, `Option<Seller>`, `Vec<Seller>`) are implemented on `main` (`#96`, `#99`) and are not yet published on crates.io.
    - **MSRV & downstream dependencies ([#161](https://github.com/wihlarkop/kumo/issues/161)):** `kumo-derive/Cargo.toml` currently declares `rust-version = "1.85"`, while `main` uses Rust 1.88+ `if let` chains; always target `kumo`'s Rust **1.94+** MSRV (isolated downstream MSRV verification is pending final QA under [#128](https://github.com/wihlarkop/kumo/issues/128) / [#136](https://github.com/wihlarkop/kumo/issues/136)). Generated `Extract` impls also currently reference `::async_trait::async_trait` (and `::serde_json::*` when `llm_fallback` is used), so downstream crates must include `async-trait`, `serde` (`features = ["derive"]`), and `serde_json` (for `llm_fallback`) in `[dependencies]` until `#161` is resolved.

## Basic Usage

In published `kumo 0.5.0` (`kumo-derive 0.1.3`), use `String` and `Option<String>` fields:

```rust
use kumo::prelude::*;
use serde::Serialize;

#[derive(Debug, Serialize, Extract)]
struct Book {
    #[extract(css = "h3 a", attr = "title")]
    title: String,

    #[extract(css = ".price_color", re = r"[\d.]+")]
    price: String,

    #[extract(css = ".availability", transform = "trim")]
    availability: Option<String>,
}

// In parse():
async fn parse(&self, res: &Response) -> Result<Output<Self::Item>, KumoError> {
    let mut books = Vec::new();
    for el in res.css("article.product_pod").iter() {
        books.push(Book::extract_from(el, None).await?);
    }
    Ok(Output::new().items(books))
}
```

On `main` (unreleased), `#[derive(Extract)]` also parses numeric scalars, booleans, `Vec<T>`, and nested `Extract` structs automatically (for example `price: f64` and `tags: Vec<String>`).

## Field Options

All options are set inside `#[extract(...)]` on each field.

### `css` (required)

The CSS selector to find the element. Must be present on every field.

```rust
#[extract(css = "h1.title")]
name: String,
```

### `attr`

Extract an HTML attribute instead of the text content.

```rust
#[extract(css = "a.product-link", attr = "href")]
url: String,

#[extract(css = "img.thumbnail", attr = "src")]
image_url: String,
```

### `re`

Apply a regex to the extracted text and return the first match or capture group.

```rust
// Extract digits from "£12.99"
#[extract(css = ".price_color", re = r"[\d.]+")]
price_value: String,

// First capture group
#[extract(css = ".rating", re = r"star-rating (\w+)")]
rating_word: String,
```

### `text`

Explicit text extraction — this is the default and can be omitted.

```rust
#[extract(css = "p.description", text)]
description: String,
```

### `default`

Fallback value when the selector finds nothing (`String` fields in published `kumo 0.5.0` / `kumo-derive 0.1.3`; also required numeric/boolean scalar fields on unreleased `main`).

```rust
#[extract(css = ".badge", default = "N/A")]
badge: String,
```

Without `default`, missing `String` fields fall back to an empty string (`""`), and `Option<String>` fields use `None`. On `main` (unreleased), missing required numeric or boolean fields return a `KumoError`, `Option<T>` fields use `None`, and `Vec<T>` fields use an empty vector.

### `transform`

Apply a string transformation after extraction. Valid values: `"trim"`, `"lowercase"`, `"uppercase"`.

```rust
#[extract(css = ".category", transform = "lowercase")]
category: String,

#[extract(css = "h1", transform = "trim")]
title: String,
```

### `llm_fallback`

Fall back to LLM extraction when the CSS selector returns empty. Two forms:

```rust
// Use a custom hint
#[extract(css = ".price", llm_fallback = "the product price including currency symbol")]
price: String,

// Use the field name as the hint
#[extract(css = ".author-name", llm_fallback)]
author: String,
```

When any `llm_fallback` field is empty after CSS extraction, kumo calls the LLM with a generated JSON schema and fills in the missing fields. Requires a LLM client to be passed:

```rust
let client = AnthropicClient::new(std::env::var("ANTHROPIC_API_KEY")?);
let book = Book::extract_from(&el, Some(&client)).await?;
```

In published `kumo 0.5.0` (`kumo-derive 0.1.3`), `llm_fallback` applies to `String` and `Option<String>` fields (and requires `serde_json = "1"` in `[dependencies]` until [#161](https://github.com/wihlarkop/kumo/issues/161) is resolved). On `main` (unreleased), `llm_fallback` is explicitly rejected on `Vec<T>` fields and cannot be combined with `default`; fallback chains are not supported.

### Nested structs _(unreleased on `main`)_

On `main` (unreleased; not available in published `kumo-derive 0.1.3`), nested fields can point at
another type that also derives or implements `Extract`. The nested field's `css`
selector chooses the sub-element, then Kumo runs that nested extractor inside
the sub-element:

```rust
#[derive(Debug, Serialize, Extract)]
struct Seller {
    #[extract(css = ".seller-name", transform = "trim")]
    name: String,

    #[extract(css = ".seller-score", re = r"\d+")]
    score: u32,
}

#[derive(Debug, Serialize, Extract)]
struct Product {
    #[extract(css = ".title")]
    title: String,

    #[extract(css = ".seller")]
    seller: Seller,

    #[extract(css = ".backup-seller")]
    backup_seller: Option<Seller>,

    #[extract(css = ".seller")]
    sellers: Vec<Seller>,
}
```

Nested fields only support `css` on the outer field. Put `attr`, `re`,
`default`, `transform`, and `llm_fallback` on the nested struct's own fields.

## Field Types

| Type | Availability | Behaviour when selector finds nothing |
|------|--------------|--------------------------------------|
| `String` | `0.5.0` (`kumo-derive 0.1.3`) | Returns `""` (or `default` value if set) |
| `Option<String>` | `0.5.0` (`kumo-derive 0.1.3`) | Returns `None` |
| numeric scalars (`u32`, `f64`, etc.) | `main` (unreleased) | Returns an extraction error unless `default` is set |
| `bool` | `main` (unreleased) | Returns an extraction error unless `default` is set |
| `Option<T>` (numeric / `bool`) | `main` (unreleased) | Returns `None` |
| `Vec<T>` | `main` (unreleased) | Returns an empty vector |
| nested `Extract` struct | `main` (unreleased) | Extracts from the first matching sub-element or returns an error when missing |
| `Option<Nested>` | `main` (unreleased) | Extracts from the first matching sub-element or returns `None` |
| `Vec<Nested>` | `main` (unreleased) | Extracts one nested value per matching sub-element |

In published `kumo 0.5.0` (`kumo-derive 0.1.3`), only bare `String` and `Option<String>` field types are supported; other field types produce a compile error.

On `main` (unreleased), supported numeric scalars are `i8`, `i16`, `i32`, `i64`, `i128`, `isize`, `u8`, `u16`, `u32`, `u64`, `u128`, `usize`, `f32`, and `f64`. For `Option<T>` and `Vec<T>` on `main`, `T` can be `String`, `bool`, or one of those numeric scalar types, and invalid scalar parses return `KumoError` messages that include the field name, target type, raw value, and parse failure. On `main`, types may also use their Rust prelude spelling or canonical `std`, `core`, and `alloc` paths (such as `String`, `std::string::String`, `u32`, `core::primitive::u32`, and `std::option::Option<T>`); custom paths and nested containers such as `Option<Vec<T>>` are not supported, except for nested struct types that implement `Extract`.

## Combining Options

Options can be combined on a single field. In published `kumo 0.5.0` (`kumo-derive 0.1.3`):

```rust
#[derive(Debug, Serialize, Extract)]
struct Product {
    // attribute + regex + transform
    #[extract(css = "span.price", attr = "data-raw", re = r"[\d.]+", transform = "trim")]
    price: String,

    // optional field with CSS fallback to LLM (requires serde_json = "1" until #161)
    #[extract(css = "div.description", llm_fallback = "product description")]
    description: Option<String>,

    // attribute with default
    #[extract(css = "a.detail-link", attr = "href", default = "#")]
    detail_url: String,
}
```

On `main` (unreleased), you can also combine options with typed scalar parsing (`price: f64`) and multi-element collection (`tags: Vec<String>`):

```rust
#[derive(Debug, Serialize, Extract)]
struct ProductMain {
    // attribute + regex + transform + f64 parse (main / unreleased)
    #[extract(css = "span.price", attr = "data-raw", re = r"[\d.]+", transform = "trim")]
    price: f64,

    // collects every matching label (main / unreleased)
    #[extract(css = ".tag", transform = "lowercase")]
    tags: Vec<String>,
}
```

## Struct Requirements

- Only **structs with named fields** are supported — tuple structs and enums will produce a compile error.
- Every field must have an `#[extract(css = "...")]` annotation — fields without it won't compile.
- The struct must also derive `serde::Serialize` to work as a kumo item.

