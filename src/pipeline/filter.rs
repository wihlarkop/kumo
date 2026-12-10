use async_trait::async_trait;

use crate::{
    error::KumoError,
    logging::{event, target},
};

use super::Pipeline;

/// Drops items when any required top-level field is missing or JSON `null`.
///
/// All non-null JSON values—including `0`, `false`, `""`, `[]`, and `{}`—are
/// preserved. Field names are checked as top-level object keys via
/// [`serde_json::Value::get`]; dotted names are matched literally rather than
/// traversed as nested paths. Passing an empty slice (`RequireFields::new(&[])`)
/// is a no-op and passes all items through.
///
/// When an item is dropped, emits a `tracing::debug!` `item.drop` event on
/// target `kumo::item` with `missing_field` set to the first missing or `null`
/// field and `reason = "missing_field"`, without logging the item payload.
///
/// # Example
/// ```rust,ignore
/// .pipeline(RequireFields::new(&["title", "price"]))
/// ```
pub struct RequireFields {
    fields: Vec<String>,
}

impl RequireFields {
    pub fn new(fields: &[&str]) -> Self {
        Self {
            fields: fields.iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[async_trait]
impl Pipeline for RequireFields {
    async fn process(
        &self,
        item: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, KumoError> {
        for field in &self.fields {
            if item.get(field).is_none_or(serde_json::Value::is_null) {
                tracing::debug!(
                    target: target::ITEM,
                    event = event::ITEM_DROP,
                    missing_field = %field,
                    reason = "missing_field",
                    "item.drop"
                );
                return Ok(None);
            }
        }
        Ok(Some(item))
    }
}

/// Drops items that do not satisfy a synchronous predicate.
///
/// # Example
/// ```rust,ignore
/// .pipeline(FilterPipeline::new(|item| {
///     item["price"].as_f64().map(|p| p > 0.0).unwrap_or(false)
/// }))
/// ```
pub struct FilterPipeline<F>
where
    F: Fn(&serde_json::Value) -> bool + Send + Sync,
{
    predicate: F,
}

impl<F> FilterPipeline<F>
where
    F: Fn(&serde_json::Value) -> bool + Send + Sync,
{
    pub fn new(predicate: F) -> Self {
        Self { predicate }
    }
}

#[async_trait]
impl<F> Pipeline for FilterPipeline<F>
where
    F: Fn(&serde_json::Value) -> bool + Send + Sync,
{
    async fn process(
        &self,
        item: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, KumoError> {
        if (self.predicate)(&item) {
            Ok(Some(item))
        } else {
            tracing::debug!(
                target: target::ITEM,
                event = event::ITEM_DROP,
                reason = "filter",
                "item.drop"
            );
            Ok(None)
        }
    }
}
