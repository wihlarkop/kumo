# Pipelines

Pipelines transform or filter items before they reach the store. Register them with `.pipeline()` — they run in order before the store receives each item.

## DropDuplicates

Drops items with duplicate values for a given field:

```rust
.pipeline(DropDuplicates::by_field("url"))
// or on multiple fields
.pipeline(DropDuplicates::on("title"))
```

Uses an in-memory `HashSet`. For large crawls combine with `max_urls` to right-size the Bloom filter.

## FilterPipeline

Keep only items matching a predicate:

```rust
.pipeline(
    FilterPipeline::new(|item: &serde_json::Value| {
        item["price"].as_f64().map(|p| p > 0.0).unwrap_or(false)
    })
)
```

Items where the predicate returns `false` are dropped silently.

## RequireFields

Drop items that are missing required top-level fields (missing key or JSON `null`):

```rust
.pipeline(RequireFields::new(&["title", "url", "price"]))
```

Useful for catching partial extractions (such as `Option<T>::None` fields that serialize to `null`) before they pollute the store.

- **Missing or `null` rejected:** An item is dropped when any required top-level field is absent or explicitly `null` (`serde_json::Value::Null`).
- **Non-null values preserved:** `0`, `0.0`, `false`, empty strings (`""`), empty arrays (`[]`), and empty objects (`{}`) are treated as present and pass through.
- **Top-level lookup & empty list:** Field names are checked on the top-level JSON object via `item.get(field)` (no recursive/dotted path traversal). `RequireFields::new(&[])` is neutral and passes all items through.
- **Diagnostics:** Dropped items emit a debug `item.drop` log (`target = "kumo::item"`) with `missing_field` set to the first missing or `null` field and `reason = "missing_field"`, without logging the item payload.

### Published `0.5.0` vs. Unreleased `main` (`v0.6.0` Migration)

| Behavior | Published `kumo 0.5.0` | Unreleased `main` (Candidate `v0.6.0`) | Migration Note |
|---|---|---|---|
| Missing top-level key (`{}`) | **Dropped** | **Dropped** | Unchanged. |
| Explicit JSON `null` (`{"price": null}`) | **Passed through** (`item.get(field).is_none()` only checked key absence) | **Dropped** (`item.get(field).is_none_or(Value::is_null)`) | Typed items with `Option<T>::None` fields (without `#[serde(skip_serializing_if = "Option::is_none")]`) or raw JSON items with `null` values in required fields are now dropped as documented. Omit optional fields from `RequireFields::new(...)` if `None`/`null` should be allowed. |
| Present non-null falsy/empty values (`0`, `false`, `""`, `[]`, `{}`) | **Passed through** | **Passed through** | Unchanged; use `FilterPipeline` when you also want to reject empty strings or non-positive numbers. |

## Custom Pipeline

```rust
use kumo::prelude::*;
use async_trait::async_trait;

pub struct NormalizePrice;

#[async_trait]
impl Pipeline for NormalizePrice {
    async fn process(
        &self,
        mut item: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, KumoError> {
        if let Some(price) = item["price"].as_str() {
            let cleaned = price.replace(['$', ','], "");
            item["price"] = serde_json::json!(cleaned);
        }
        Ok(Some(item))   // return None to drop the item
    }
}
```

Return `Ok(None)` to drop the item, `Ok(Some(item))` to pass it through (possibly modified).

## Chaining Example

```rust
CrawlEngine::builder()
    .pipeline(RequireFields::new(&["title", "price"]))
    .pipeline(DropDuplicates::by_field("url"))
    .pipeline(NormalizePrice)
    .store(JsonlStore::new("products.jsonl")?)
    .run(ProductSpider)
    .await?;
```

Pipelines run in registration order — items pass through `RequireFields` → `DropDuplicates` → `NormalizePrice` → store.

