//! Relational query execution: CTEs, joins, filtering, grouping, set operations,
//! DISTINCT, ORDER BY, OFFSET, and LIMIT.

use super::agg::expr_has_agg;
use super::ast::{
    CteDef, EvalRow, ExtQuery, JoinKind, OrderItem, QueryBody, ScalarExpr, SelectItem, SelectStmt,
    SetOpKind, SourceKind, TableSource,
};
use super::eval::{eval_predicate, ColInfo, EvalCtx};
use super::post_ops::{apply_offset_limit, apply_set_op, sort_rows};
use super::project::{project_flat, project_grouped};
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use moirai_parallel::ParallelSlice;
use std::collections::{HashMap, HashSet};

const MAX_RECURSIVE_ITERS: usize = 1000;

/// Materialized intermediate relation.
#[derive(Debug, Clone)]
pub(crate) struct TableData {
    pub(super) layout: Vec<ColInfo>,
    pub(crate) rows: Vec<EvalRow>,
}

impl TableData {
    pub(super) fn column_names(&self) -> Vec<String> {
        self.layout.iter().map(|c| c.name.clone()).collect()
    }
}

pub(super) fn execute_query<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &super::super::QueryExecutor<S>,
    query: &ExtQuery,
    params: &[DataType],
    outer_ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    let committed: HashSet<u64> = executor
        .transaction_manager
        .get_committed_tx_ids_snapshot()
        .into_iter()
        .map(|id| id.0)
        .collect();
    let snapshot_id =
        executor.transaction_manager.current_active_transaction_id().map_or(0, |id| id.0);
    let raw = executor
        .store
        .read()
        .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
        .scan_visible(snapshot_id, &committed)?;
    execute_query_on_rows(&raw, executor.sql_parity_profile, query, params, outer_ctes)
}

pub(crate) fn execute_query_on_rows(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    query: &ExtQuery,
    params: &[DataType],
    outer_ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    let mut ctes = outer_ctes.clone();
    for cte in &query.ctes {
        let data = eval_cte(raw, sql_parity_profile, cte, query.recursive, params, &ctes)?;
        ctes.insert(cte.name.to_ascii_lowercase(), data);
    }
    let mut result = match &query.body {
        QueryBody::Select(stmt) => {
            execute_select(raw, sql_parity_profile, stmt, params, &ctes, &query.order_by)?
        }
        QueryBody::SetOp { .. } => {
            let mut res = execute_body(raw, sql_parity_profile, &query.body, params, &ctes)?;
            if !query.order_by.is_empty() {
                sort_rows(&mut res, &query.order_by, params)?;
            }
            res
        }
    };
    apply_offset_limit(&mut result.rows, query.offset.as_ref(), query.limit.as_ref(), params)?;
    Ok(result)
}

fn eval_cte(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    cte: &CteDef,
    recursive: bool,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    if recursive {
        if let QueryBody::SetOp {
            kind: kind @ (SetOpKind::Union | SetOpKind::UnionAll),
            left,
            right,
        } = &cte.query.body
        {
            let mut base = execute_body(raw, sql_parity_profile, left, params, ctes)?;
            if !cte.column_aliases.is_empty() {
                rename_layout(&mut base, &cte.column_aliases, &cte.name)?;
            } else {
                for c in &mut base.layout {
                    c.table = Some(cte.name.clone());
                }
            }
            let mut working = base.clone();
            let mut all_rows = base.rows;
            let mut seen: HashSet<EvalRow> = if *kind == SetOpKind::Union {
                all_rows.iter().cloned().collect()
            } else {
                HashSet::new()
            };
            let mut iters = 0usize;
            while !working.rows.is_empty() {
                iters += 1;
                if iters > MAX_RECURSIVE_ITERS {
                    return Err(OxidbError::Execution(
                        "Recursive CTE exceeded maximum iteration limit".into(),
                    ));
                }
                let mut inner_ctes = ctes.clone();
                inner_ctes.insert(cte.name.to_ascii_lowercase(), working);
                let step = execute_body(raw, sql_parity_profile, right, params, &inner_ctes)?;
                let mut next_rows = Vec::new();
                for row in step.rows {
                    if *kind == SetOpKind::Union && !seen.insert(row.clone()) {
                        continue;
                    }
                    all_rows.push(row.clone());
                    next_rows.push(row);
                }
                working = TableData { layout: base.layout.clone(), rows: next_rows };
            }
            let mut data = TableData { layout: base.layout, rows: all_rows };
            if !cte.query.order_by.is_empty() {
                sort_rows(&mut data, &cte.query.order_by, params)?;
            }
            apply_offset_limit(
                &mut data.rows,
                cte.query.offset.as_ref(),
                cte.query.limit.as_ref(),
                params,
            )?;
            return Ok(data);
        }
    }
    let mut data = execute_query_on_rows(raw, sql_parity_profile, &cte.query, params, ctes)?;
    if !cte.column_aliases.is_empty() {
        rename_layout(&mut data, &cte.column_aliases, &cte.name)?;
    } else {
        for c in &mut data.layout {
            c.table = Some(cte.name.clone());
        }
    }
    Ok(data)
}

fn rename_layout(
    data: &mut TableData,
    aliases: &[String],
    table_name: &str,
) -> Result<(), OxidbError> {
    if aliases.len() != data.layout.len() {
        return Err(OxidbError::SqlParsing(format!(
            "CTE '{table_name}' specifies {} column aliases, got {}",
            aliases.len(),
            data.layout.len()
        )));
    }
    for (col, alias) in data.layout.iter_mut().zip(aliases) {
        col.table = Some(table_name.to_owned());
        col.name = alias.clone();
    }
    Ok(())
}

fn execute_body(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    body: &QueryBody,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    match body {
        QueryBody::Select(stmt) => execute_select(raw, sql_parity_profile, stmt, params, ctes, &[]),
        QueryBody::SetOp { kind, left, right } => {
            let lhs = execute_body(raw, sql_parity_profile, left, params, ctes)?;
            let rhs = execute_body(raw, sql_parity_profile, right, params, ctes)?;
            apply_set_op(*kind, lhs, rhs)
        }
    }
}

fn execute_select(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    stmt: &SelectStmt,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
    outer_order_by: &[OrderItem],
) -> Result<TableData, OxidbError> {
    let mut current = match &stmt.from {
        None => TableData { layout: Vec::new(), rows: vec![EvalRow::new(Vec::new())] },
        Some(src) => load_source(raw, sql_parity_profile, src, params, ctes)?,
    };
    for join in &stmt.joins {
        let right = load_source(raw, sql_parity_profile, &join.source, params, ctes)?;
        current = execute_join(join.kind, current, right, join.on.as_ref(), params)?;
    }
    if let Some(cond) = &stmt.where_clause {
        let layout = &current.layout;
        let flags: Vec<Result<bool, OxidbError>> = current.rows.par().map_collect(|row| {
            let ctx = EvalCtx { layout, row: row.cells(), params, agg_values: None };
            eval_predicate(cond, &ctx)
        });
        let mut kept = Vec::new();
        for (row, matched) in current.rows.into_iter().zip(flags) {
            if matched? {
                kept.push(row);
            }
        }
        current.rows = kept;
    }
    let effective_order = if outer_order_by.is_empty() { &stmt.order_by } else { outer_order_by };
    let has_agg = !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || stmt
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if expr_has_agg(expr)))
        || effective_order.iter().any(|o| expr_has_agg(&o.expr));

    let mut out = if has_agg {
        project_grouped(&current, stmt, params, if stmt.distinct { &[] } else { effective_order })?
    } else {
        project_flat(
            &current,
            &stmt.items,
            params,
            if stmt.distinct { &[] } else { effective_order },
        )?
    };
    if stmt.distinct {
        let mut seen = HashSet::new();
        out.rows.retain(|r| seen.insert(r.clone()));
        if !effective_order.is_empty() {
            sort_rows(&mut out, effective_order, params)?;
        }
    }
    apply_offset_limit(&mut out.rows, stmt.offset.as_ref(), stmt.limit.as_ref(), params)?;
    Ok(out)
}

fn load_source(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    source: &TableSource,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    let mut data = match &source.kind {
        SourceKind::Subquery(sub) => {
            execute_query_on_rows(raw, sql_parity_profile, sub, params, ctes)?
        }
        SourceKind::Table(name) => {
            if let Some(cte) = ctes.get(&name.to_ascii_lowercase()) {
                cte.clone()
            } else {
                scan_base_table(raw, sql_parity_profile, name)?
            }
        }
    };
    if let Some(alias) = &source.alias {
        for col in &mut data.layout {
            col.table = Some(alias.clone());
        }
    }
    Ok(data)
}

fn scan_base_table(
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
    let schema: crate::core::types::Schema =
        serde_json::from_slice(schema_bytes).map_err(OxidbError::Json)?;

    let pk_cols = schema.primary_key_columns();
    let single_pk = (pk_cols.len() == 1).then(|| pk_cols[0]);
    let prefix = if pk_cols.len() > 1 {
        format!("{table_name}_cpk_")
    } else if let Some(col) = single_pk {
        format!("{table_name}_pk_{col}_")
    } else {
        format!("{table_name}_")
    };
    let mut rows = Vec::new();
    for (key, bytes) in raw {
        if key.starts_with(b"schema:")
            || key.starts_with(b"_schema_")
            || key.starts_with(b"sys:seq:")
            || key.starts_with(b"sys:index:")
        {
            continue;
        }
        let Some(suffix) = key.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        if pk_cols.is_empty()
            && std::str::from_utf8(suffix)
                .ok()
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .is_none()
        {
            continue;
        }
        let cells = if sql_parity_profile
            && pk_cols.len() == 1
            && schema
                .columns
                .iter()
                .find(|c| c.name == pk_cols[0])
                .is_some_and(|c| c.data_type == crate::core::common::types::ColumnType::Integer)
        {
            let (_, vals) = super::super::profile_rows::decode_profile_row_for_schema(
                key, bytes, table_name, &schema,
            )?;
            vals
        } else {
            let val = crate::core::common::serialization::deserialize_data_type(bytes)?;
            let DataType::Map(map) = val else {
                return Err(OxidbError::Storage("Expected row map".into()));
            };
            schema
                .columns
                .iter()
                .map(|c| map.0.get(c.name.as_bytes()).cloned().unwrap_or(DataType::Null))
                .collect()
        };
        rows.push(EvalRow::new(cells));
    }
    let layout = schema
        .columns
        .iter()
        .map(|c| ColInfo::new(Some(table_name.to_owned()), c.name.clone()))
        .collect();
    Ok(TableData { layout, rows })
}

fn execute_join(
    kind: JoinKind,
    left: TableData,
    right: TableData,
    on: Option<&ScalarExpr>,
    params: &[DataType],
) -> Result<TableData, OxidbError> {
    let mut layout = left.layout.clone();
    layout.extend(right.layout.clone());
    let left_len = left.layout.len();
    let right_len = right.layout.len();
    let mut rows = Vec::new();
    let mut right_matched = vec![false; right.rows.len()];

    for lrow in &left.rows {
        let mut l_matched = false;
        for (ri, rrow) in right.rows.iter().enumerate() {
            let mut combined = Vec::with_capacity(left_len + right_len);
            combined.extend_from_slice(lrow.cells());
            combined.extend_from_slice(rrow.cells());
            let matches = match (kind, on) {
                (JoinKind::Cross, _) => true,
                (_, Some(cond)) => {
                    let ctx = EvalCtx { layout: &layout, row: &combined, params, agg_values: None };
                    eval_predicate(cond, &ctx)?
                }
                (_, None) => true,
            };
            if matches {
                l_matched = true;
                right_matched[ri] = true;
                rows.push(EvalRow::new(combined));
            }
        }
        if !l_matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
            let mut combined = Vec::with_capacity(left_len + right_len);
            combined.extend_from_slice(lrow.cells());
            combined.resize(left_len + right_len, DataType::Null);
            rows.push(EvalRow::new(combined));
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        for (ri, rrow) in right.rows.iter().enumerate() {
            if !right_matched[ri] {
                let mut combined = vec![DataType::Null; left_len];
                combined.extend_from_slice(rrow.cells());
                rows.push(EvalRow::new(combined));
            }
        }
    }
    Ok(TableData { layout, rows })
}
