//! Zero-copy MVCC table scanning, O(1) primary-key lookups, and secondary
//! index seeks for the extended relational engine.

use super::ast::{BinOp, EvalRow, ScalarExpr, UnOp};
use super::engine::TableData;
use super::eval::ColInfo;
use crate::core::common::hex;
use crate::core::common::OxidbError;
use crate::core::indexing::manager::IndexManager;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::IndexMeta;
use crate::core::types::{DataType, Schema};
use std::collections::HashSet;
use std::sync::{Arc, RwLock};

const INDEX_PREFIX: &[u8] = b"sys:index:";

/// Borrowed read context for executing relational queries without copying the full store.
pub(crate) struct RowSource<'a, S: KeyValueStore<Vec<u8>, Vec<u8>>> {
    pub(crate) store: &'a S,
    pub(crate) snapshot_id: u64,
    pub(crate) committed: &'a HashSet<u64>,
    pub(crate) index_manager: Option<&'a Arc<RwLock<IndexManager>>>,
    pub(crate) sql_parity_profile: bool,
    pub(crate) index_cache_valid: bool,
}

type RawKvRows = Vec<(Vec<u8>, Vec<u8>)>;

impl<'a, S: KeyValueStore<Vec<u8>, Vec<u8>>> RowSource<'a, S> {
    pub(crate) fn scan_visible_fallback(&self) -> Result<RawKvRows, OxidbError> {
        self.store.scan_visible(self.snapshot_id, self.committed)
    }

    pub(crate) fn load_visible_value(&self, key: &[u8]) -> Result<Option<Vec<u8>>, OxidbError> {
        let key_vec = key.to_vec();
        match self.store.borrowed_visible_value(&key_vec, self.snapshot_id, self.committed) {
            Ok(val) => Ok(val.cloned()),
            Err(OxidbError::NotImplemented { .. }) => {
                self.store.get(&key_vec, self.snapshot_id, self.committed)
            }
            Err(err) => Err(err),
        }
    }
}

pub(super) fn scan_table_with_hint<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
    table_name: &str,
    filter_hint: Option<&ScalarExpr>,
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    let schema_key = format!("schema:{table_name}");
    let schema_bytes = source
        .load_visible_value(schema_key.as_bytes())?
        .ok_or_else(|| OxidbError::TableNotFound(table_name.to_owned()))?;
    let schema: Schema = serde_json::from_slice(&schema_bytes).map_err(OxidbError::Json)?;
    let layout: Vec<ColInfo> = schema
        .columns
        .iter()
        .map(|c| ColInfo::new(Some(table_name.to_owned()), c.name.clone()))
        .collect();

    let pk_cols = schema.primary_key_columns();
    let single_pk = (pk_cols.len() == 1).then(|| pk_cols[0]);
    let eq_preds =
        filter_hint.map(|expr| collect_eq_predicates(expr, table_name, params)).unwrap_or_default();

    // Fast Path 1: O(1) single-column primary-key point lookup.
    if let Some(pk_col) = single_pk {
        if let Some(pk_val) = find_eq_value(&eq_preds, pk_col) {
            if let Some(row_key) = encode_single_pk_lookup(table_name, pk_col, &schema, pk_val)? {
                if let Some(bytes) = source.load_visible_value(&row_key)? {
                    let cells = decode_row_cells(
                        source.sql_parity_profile,
                        table_name,
                        &schema,
                        &pk_cols,
                        &row_key,
                        &bytes,
                    )?;
                    return Ok(TableData { layout, rows: vec![EvalRow::new(cells)] });
                }
                if is_parity_int_pk(source.sql_parity_profile, &schema, &pk_cols) {
                    return Ok(TableData { layout, rows: Vec::new() });
                }
            }
        }
    }

    // Fast Path 2: O(k) secondary index seek (only when index cache is sound).
    if source.index_cache_valid {
        if let Some(idx_mgr) = source.index_manager {
            if let Some(rows) =
                try_index_seek(source, idx_mgr, table_name, &schema, &pk_cols, &eq_preds)?
            {
                return Ok(TableData { layout, rows });
            }
        }
    }

    // Fast Path 3: zero-copy prefix table scan.
    let prefix = row_prefix(table_name, &pk_cols);
    let rows = match source.store.borrowed_visible_rows(source.snapshot_id, source.committed) {
        Ok(iter) => {
            let mut out = Vec::new();
            for (key, bytes) in iter {
                if !is_table_row_key(key, &prefix, pk_cols.is_empty()) {
                    continue;
                }
                let cells = decode_row_cells(
                    source.sql_parity_profile,
                    table_name,
                    &schema,
                    &pk_cols,
                    key,
                    bytes,
                )?;
                out.push(EvalRow::new(cells));
            }
            out
        }
        Err(OxidbError::NotImplemented { .. }) => {
            let raw = source.scan_visible_fallback()?;
            let mut out = Vec::new();
            for (key, bytes) in raw {
                if !is_table_row_key(&key, &prefix, pk_cols.is_empty()) {
                    continue;
                }
                let cells = decode_row_cells(
                    source.sql_parity_profile,
                    table_name,
                    &schema,
                    &pk_cols,
                    &key,
                    &bytes,
                )?;
                out.push(EvalRow::new(cells));
            }
            out
        }
        Err(err) => return Err(err),
    };
    Ok(TableData { layout, rows })
}

fn try_index_seek<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
    idx_mgr: &Arc<RwLock<IndexManager>>,
    table_name: &str,
    schema: &Schema,
    pk_cols: &[&str],
    eq_preds: &[(String, DataType)],
) -> Result<Option<Vec<EvalRow>>, OxidbError> {
    if eq_preds.is_empty() {
        return Ok(None);
    }
    let metas = list_table_index_metas(source, table_name)?;
    let mgr = idx_mgr.read().map_err(|e| OxidbError::LockTimeout(format!("index read: {e}")))?;

    // Check multi-column/secondary `pidx_<name>` indexes first.
    for meta in &metas {
        let mut tuple = Vec::with_capacity(meta.columns.len());
        let mut all_present = true;
        for col in &meta.columns {
            match find_eq_value(eq_preds, col) {
                Some(v) if !matches!(v, DataType::Null) => tuple.push(v.clone()),
                _ => {
                    all_present = false;
                    break;
                }
            }
        }
        if !all_present {
            continue;
        }
        let idx_name = format!("pidx_{}", meta.name);
        if mgr.get_index(&idx_name).is_none() {
            continue;
        }
        let encoded = serde_json::to_vec(&tuple).map_err(OxidbError::Json)?;
        if let Ok(found) = mgr.find_by_index(&idx_name, &encoded) {
            return Ok(Some(fetch_candidate_rows(
                source,
                table_name,
                schema,
                pk_cols,
                found.unwrap_or_default(),
            )?));
        }
    }

    // Check single-column `idx_<table>_<col>` indexes.
    for (col_name, val) in eq_preds {
        if matches!(val, DataType::Null) {
            continue;
        }
        let idx_name = format!("idx_{table_name}_{col_name}");
        if mgr.get_index(&idx_name).is_none() {
            continue;
        }
        let encoded = crate::core::common::serialization::serialize_data_type(val)?;
        if let Ok(found) = mgr.find_by_index(&idx_name, &encoded) {
            return Ok(Some(fetch_candidate_rows(
                source,
                table_name,
                schema,
                pk_cols,
                found.unwrap_or_default(),
            )?));
        }
    }
    Ok(None)
}

fn fetch_candidate_rows<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
    table_name: &str,
    schema: &Schema,
    pk_cols: &[&str],
    row_keys: Vec<Vec<u8>>,
) -> Result<Vec<EvalRow>, OxidbError> {
    let mut seen = HashSet::with_capacity(row_keys.len());
    let mut rows = Vec::with_capacity(row_keys.len());
    for rk in row_keys {
        if !seen.insert(rk.clone()) {
            continue;
        }
        if let Some(bytes) = source.load_visible_value(&rk)? {
            let cells = decode_row_cells(
                source.sql_parity_profile,
                table_name,
                schema,
                pk_cols,
                &rk,
                &bytes,
            )?;
            rows.push(EvalRow::new(cells));
        }
    }
    Ok(rows)
}

fn list_table_index_metas<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
    table_name: &str,
) -> Result<Vec<IndexMeta>, OxidbError> {
    let mut metas = Vec::new();
    match source.store.borrowed_visible_rows(source.snapshot_id, source.committed) {
        Ok(iter) => {
            for (k, v) in iter {
                if k.starts_with(INDEX_PREFIX) {
                    let meta: IndexMeta = serde_json::from_slice(v).map_err(OxidbError::Json)?;
                    if meta.table.eq_ignore_ascii_case(table_name) {
                        metas.push(meta);
                    }
                }
            }
        }
        Err(OxidbError::NotImplemented { .. }) => {
            for (k, v) in source.store.scan_visible(source.snapshot_id, source.committed)? {
                if k.starts_with(INDEX_PREFIX) {
                    let meta: IndexMeta = serde_json::from_slice(&v).map_err(OxidbError::Json)?;
                    if meta.table.eq_ignore_ascii_case(table_name) {
                        metas.push(meta);
                    }
                }
            }
        }
        Err(err) => return Err(err),
    }
    Ok(metas)
}

fn is_parity_int_pk(sql_parity_profile: bool, schema: &Schema, pk_cols: &[&str]) -> bool {
    sql_parity_profile
        && pk_cols.len() == 1
        && schema
            .columns
            .iter()
            .find(|c| c.name == pk_cols[0])
            .is_some_and(|c| c.data_type == crate::core::common::types::ColumnType::Integer)
}

fn row_prefix(table_name: &str, pk_cols: &[&str]) -> String {
    if pk_cols.len() > 1 {
        format!("{table_name}_cpk_")
    } else if pk_cols.len() == 1 {
        format!("{table_name}_pk_{}_", pk_cols[0])
    } else {
        format!("{table_name}_")
    }
}

fn is_table_row_key(key: &[u8], prefix: &str, keyless: bool) -> bool {
    if key.starts_with(b"schema:")
        || key.starts_with(b"_schema_")
        || key.starts_with(b"sys:seq:")
        || key.starts_with(b"sys:index:")
    {
        return false;
    }
    let Some(suffix) = key.strip_prefix(prefix.as_bytes()) else {
        return false;
    };
    if keyless {
        return std::str::from_utf8(suffix)
            .ok()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .is_some();
    }
    true
}

fn decode_row_cells(
    sql_parity_profile: bool,
    table_name: &str,
    schema: &Schema,
    pk_cols: &[&str],
    key: &[u8],
    bytes: &[u8],
) -> Result<Vec<DataType>, OxidbError> {
    if is_parity_int_pk(sql_parity_profile, schema, pk_cols) {
        let (_, vals) = super::super::profile_rows::decode_profile_row_for_schema(
            key, bytes, table_name, schema,
        )?;
        return Ok(vals);
    }
    let val = crate::core::common::serialization::deserialize_data_type(bytes)?;
    let DataType::Map(map) = val else {
        return Err(OxidbError::Storage("Expected row map".into()));
    };
    Ok(schema
        .columns
        .iter()
        .map(|c| map.0.get(c.name.as_bytes()).cloned().unwrap_or(DataType::Null))
        .collect())
}

fn encode_single_pk_lookup(
    table_name: &str,
    pk_col: &str,
    schema: &Schema,
    val: &DataType,
) -> Result<Option<Vec<u8>>, OxidbError> {
    if matches!(val, DataType::Null) {
        return Ok(None);
    }
    let col_def = schema.columns.iter().find(|c| c.name == pk_col);
    if matches!(val, DataType::Integer(_)) {
        return Ok(Some(super::super::utils::legacy_sql_primary_key(table_name, pk_col, val)));
    }
    if col_def.is_some_and(|c| c.data_type == crate::core::common::types::ColumnType::Integer) {
        return Ok(None);
    }
    let raw = serde_json::to_vec(val).map_err(OxidbError::Json)?;
    Ok(Some(format!("{table_name}_pk_{pk_col}_{}", hex::encode(&raw)).into_bytes()))
}

fn find_eq_value<'a>(preds: &'a [(String, DataType)], col: &str) -> Option<&'a DataType> {
    preds.iter().find(|(c, _)| c.eq_ignore_ascii_case(col)).map(|(_, v)| v)
}

fn collect_eq_predicates(
    expr: &ScalarExpr,
    table_name: &str,
    params: &[DataType],
) -> Vec<(String, DataType)> {
    let mut out = Vec::new();
    collect_eq_inner(expr, table_name, params, &mut out);
    out
}

fn collect_eq_inner(
    expr: &ScalarExpr,
    table_name: &str,
    params: &[DataType],
    out: &mut Vec<(String, DataType)>,
) {
    match expr {
        ScalarExpr::Binary { op: BinOp::And, left, right } => {
            collect_eq_inner(left, table_name, params, out);
            collect_eq_inner(right, table_name, params, out);
        }
        ScalarExpr::Binary { op: BinOp::Eq, left, right } => {
            if let (Some(col), Some(val)) =
                (extract_col(left, table_name), extract_const(right, params))
            {
                out.push((col, val));
            } else if let (Some(val), Some(col)) =
                (extract_const(left, params), extract_col(right, table_name))
            {
                out.push((col, val));
            }
        }
        _ => {}
    }
}

fn extract_col(expr: &ScalarExpr, table_name: &str) -> Option<String> {
    let ScalarExpr::Column { table, name } = expr else {
        return None;
    };
    if table.as_deref().is_some_and(|t| !t.eq_ignore_ascii_case(table_name)) {
        return None;
    }
    Some(name.clone())
}

fn extract_const(expr: &ScalarExpr, params: &[DataType]) -> Option<DataType> {
    match expr {
        ScalarExpr::Int(i) => Some(DataType::Integer(*i)),
        ScalarExpr::Str(s) => Some(DataType::String(s.clone())),
        ScalarExpr::Bool(b) => Some(DataType::Boolean(*b)),
        ScalarExpr::Decimal(d) => Some(DataType::Decimal(*d)),
        ScalarExpr::Param(idx) => params.get(*idx).cloned(),
        ScalarExpr::Unary { op: UnOp::Neg, expr } => match expr.as_ref() {
            ScalarExpr::Int(i) => i.checked_neg().map(DataType::Integer),
            ScalarExpr::Decimal(d) => d.checked_neg().ok().map(DataType::Decimal),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn scan_base_table_from_rows(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    table_name: &str,
) -> Result<TableData, OxidbError> {
    let schema_key = format!("schema:{table_name}");
    let schema_bytes = raw
        .iter()
        .find(|(k, _)| k.as_slice() == schema_key.as_bytes())
        .map(|(_, v)| v.as_slice())
        .ok_or_else(|| OxidbError::TableNotFound(table_name.to_owned()))?;
    let schema: Schema = serde_json::from_slice(schema_bytes).map_err(OxidbError::Json)?;
    let pk_cols = schema.primary_key_columns();
    let prefix = row_prefix(table_name, &pk_cols);
    let mut rows = Vec::new();
    for (key, bytes) in raw {
        if !is_table_row_key(key, &prefix, pk_cols.is_empty()) {
            continue;
        }
        let cells =
            decode_row_cells(sql_parity_profile, table_name, &schema, &pk_cols, key, bytes)?;
        rows.push(EvalRow::new(cells));
    }
    let layout = schema
        .columns
        .iter()
        .map(|c| ColInfo::new(Some(table_name.to_owned()), c.name.clone()))
        .collect();
    Ok(TableData { layout, rows })
}
