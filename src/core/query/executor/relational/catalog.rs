//! Catalog and view metadata loading helpers for INFORMATION_SCHEMA and view expansion.

use super::scan::RowSource;
use crate::core::common::OxidbError;
use crate::core::query::executor::views::{ViewMeta, VIEW_PREFIX};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::Schema;

pub(super) type CatalogMetadata = (Vec<(String, Schema)>, Vec<ViewMeta>);

pub(super) fn load_catalog_metadata<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
) -> Result<CatalogMetadata, OxidbError> {
    let mut schemas = Vec::new();
    let mut views = Vec::new();
    let mut collect_kv = |k: &[u8], v: &[u8]| -> Result<(), OxidbError> {
        if let Some(name) = k.strip_prefix(b"schema:") {
            if let Ok(table) = std::str::from_utf8(name) {
                if let Ok(schema) = serde_json::from_slice::<Schema>(v) {
                    schemas.push((table.to_owned(), schema));
                }
            }
        } else if k.starts_with(VIEW_PREFIX) {
            let meta: ViewMeta = serde_json::from_slice(v).map_err(OxidbError::Json)?;
            views.push(meta);
        }
        Ok(())
    };
    match source.store.borrowed_visible_rows(source.snapshot_id, source.committed) {
        Ok(iter) => {
            for (k, v) in iter {
                collect_kv(k, v)?;
            }
        }
        Err(OxidbError::NotImplemented { .. }) => {
            for (k, v) in source.store.scan_visible(source.snapshot_id, source.committed)? {
                collect_kv(&k, &v)?;
            }
        }
        Err(err) => return Err(err),
    }
    schemas.sort_by(|a, b| a.0.cmp(&b.0));
    views.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((schemas, views))
}

pub(super) fn load_view_meta<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
    name: &str,
) -> Result<Option<ViewMeta>, OxidbError> {
    let key = format!("sys:view:{}", name.to_ascii_lowercase());
    let Some(bytes) = source.load_visible_value(key.as_bytes())? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes).map(Some).map_err(OxidbError::Json)
}

pub(super) fn load_catalog_metadata_from_rows(
    raw: &[(Vec<u8>, Vec<u8>)],
) -> Result<CatalogMetadata, OxidbError> {
    let mut schemas = Vec::new();
    let mut views = Vec::new();
    for (k, v) in raw {
        if let Some(name) = k.strip_prefix(b"schema:") {
            if let Ok(table) = std::str::from_utf8(name) {
                if let Ok(schema) = serde_json::from_slice::<Schema>(v) {
                    schemas.push((table.to_owned(), schema));
                }
            }
        } else if k.starts_with(VIEW_PREFIX) {
            let meta: ViewMeta = serde_json::from_slice(v).map_err(OxidbError::Json)?;
            views.push(meta);
        }
    }
    schemas.sort_by(|a, b| a.0.cmp(&b.0));
    views.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((schemas, views))
}

pub(super) fn load_view_meta_from_rows(
    raw: &[(Vec<u8>, Vec<u8>)],
    name: &str,
) -> Result<Option<ViewMeta>, OxidbError> {
    let key = format!("sys:view:{}", name.to_ascii_lowercase());
    let Some((_, bytes)) = raw.iter().find(|(k, _)| k.as_slice() == key.as_bytes()) else {
        return Ok(None);
    };
    serde_json::from_slice(bytes).map(Some).map_err(OxidbError::Json)
}
