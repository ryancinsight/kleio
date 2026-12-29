//! Relational query execution: CTEs, views, INFORMATION_SCHEMA, subqueries,
//! joins, filtering, grouping, windowing, set operations, DISTINCT, ORDER BY, LIMIT/OFFSET.

use super::agg::expr_has_agg;
use super::ast::{
    CteDef, EvalRow, ExtQuery, OrderItem, QueryBody, ScalarExpr, SelectItem, SelectStmt, SetOpKind,
    SourceKind, TableSource,
};
use super::catalog::{
    load_catalog_metadata, load_catalog_metadata_from_rows, load_view_meta,
    load_view_meta_from_rows, CatalogMetadata,
};
use super::eval::{eval_predicate, ColInfo, EvalCtx};
use super::expr_parser::Cursor;
use super::join::execute_join;
use super::lexer::tokenize;
use super::post_ops::{apply_offset_limit, apply_set_op, sort_rows};
use super::project::{project_flat, project_grouped};
use super::scan::{scan_base_table_from_rows, scan_table_with_hint, RowSource};
use super::subquery::{expr_has_subquery, OuterScope};
use crate::core::common::OxidbError;
use crate::core::query::executor::views::{materialize_information_schema, ViewMeta};
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::DataType;
use moirai_parallel::ParallelSlice;
use std::collections::{HashMap, HashSet};

const MAX_RECURSIVE_ITERS: usize = 1000;
const MAX_VIEW_DEPTH: usize = 16;

/// Materialized intermediate relation.
#[derive(Debug, Clone)]
pub(crate) struct TableData {
    pub(crate) layout: Vec<ColInfo>,
    pub(crate) rows: Vec<EvalRow>,
}

impl TableData {
    pub(crate) fn column_names(&self) -> Vec<String> {
        self.layout.iter().map(|c| c.name.clone()).collect()
    }
}

enum ScanBackend<'a, S: KeyValueStore<Vec<u8>, Vec<u8>>> {
    Store(&'a RowSource<'a, S>),
    Rows { raw: &'a [(Vec<u8>, Vec<u8>)], sql_parity_profile: bool },
}

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> ScanBackend<'_, S> {
    fn scan_table(
        &self,
        table_name: &str,
        filter_hint: Option<&ScalarExpr>,
        params: &[DataType],
    ) -> Result<TableData, OxidbError> {
        match self {
            Self::Store(source) => scan_table_with_hint(source, table_name, filter_hint, params),
            Self::Rows { raw, sql_parity_profile } => {
                scan_base_table_from_rows(raw, *sql_parity_profile, table_name)
            }
        }
    }

    fn catalog_metadata(&self) -> Result<CatalogMetadata, OxidbError> {
        match self {
            Self::Store(source) => load_catalog_metadata(source),
            Self::Rows { raw, .. } => load_catalog_metadata_from_rows(raw),
        }
    }

    fn view_meta(&self, name: &str) -> Result<Option<ViewMeta>, OxidbError> {
        match self {
            Self::Store(source) => load_view_meta(source, name),
            Self::Rows { raw, .. } => load_view_meta_from_rows(raw, name),
        }
    }
}

pub(crate) fn execute_query<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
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
    let store =
        executor.store.read().map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?;
    let source = RowSource {
        store: &*store,
        snapshot_id,
        committed: &committed,
        index_manager: Some(&executor.index_manager),
        sql_parity_profile: executor.sql_parity_profile,
        index_cache_valid: executor.index_cache_valid,
    };
    execute_query_on_source(&source, query, params, outer_ctes)
}

pub(super) fn execute_query_on_source<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    source: &RowSource<'_, S>,
    query: &ExtQuery,
    params: &[DataType],
    outer_ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    execute_query_with_backend(&ScanBackend::Store(source), query, params, outer_ctes, None, 0)
}

pub(crate) fn execute_query_on_rows(
    raw: &[(Vec<u8>, Vec<u8>)],
    sql_parity_profile: bool,
    query: &ExtQuery,
    params: &[DataType],
    outer_ctes: &HashMap<String, TableData>,
) -> Result<TableData, OxidbError> {
    let backend: ScanBackend<'_, crate::core::storage::engine::SimpleFileKvStore> =
        ScanBackend::Rows { raw, sql_parity_profile };
    execute_query_with_backend(&backend, query, params, outer_ctes, None, 0)
}

fn execute_query_with_backend<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    backend: &ScanBackend<'_, S>,
    query: &ExtQuery,
    params: &[DataType],
    outer_ctes: &HashMap<String, TableData>,
    outer: Option<&OuterScope<'_>>,
    view_depth: usize,
) -> Result<TableData, OxidbError> {
    let mut local;
    let ctes = if query.ctes.is_empty() {
        outer_ctes
    } else {
        local = outer_ctes.clone();
        for cte in &query.ctes {
            let data = eval_cte(backend, cte, query.recursive, params, &local, outer, view_depth)?;
            local.insert(cte.name.to_ascii_lowercase(), data);
        }
        &local
    };
    let mut result = match &query.body {
        QueryBody::Select(stmt) => {
            execute_select(backend, stmt, params, ctes, &query.order_by, outer, view_depth)?
        }
        QueryBody::SetOp { .. } => {
            let mut res = execute_body(backend, &query.body, params, ctes, outer, view_depth)?;
            if !query.order_by.is_empty() {
                sort_rows(&mut res, &query.order_by, params)?;
            }
            res
        }
    };
    apply_offset_limit(&mut result.rows, query.offset.as_ref(), query.limit.as_ref(), params)?;
    Ok(result)
}

fn eval_cte<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    backend: &ScanBackend<'_, S>,
    cte: &CteDef,
    recursive: bool,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
    outer: Option<&OuterScope<'_>>,
    view_depth: usize,
) -> Result<TableData, OxidbError> {
    if recursive {
        if let QueryBody::SetOp {
            kind: kind @ (SetOpKind::Union | SetOpKind::UnionAll),
            left,
            right,
        } = &cte.query.body
        {
            let mut base = execute_body(backend, left, params, ctes, outer, view_depth)?;
            rename_or_tag(&mut base, &cte.column_aliases, &cte.name)?;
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
                let step = execute_body(backend, right, params, &inner_ctes, outer, view_depth)?;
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
    let mut data =
        execute_query_with_backend(backend, &cte.query, params, ctes, outer, view_depth)?;
    rename_or_tag(&mut data, &cte.column_aliases, &cte.name)?;
    Ok(data)
}

fn rename_or_tag(
    data: &mut TableData,
    aliases: &[String],
    table_name: &str,
) -> Result<(), OxidbError> {
    if aliases.is_empty() {
        for c in &mut data.layout {
            c.table = Some(table_name.to_owned());
        }
        return Ok(());
    }
    if aliases.len() != data.layout.len() {
        return Err(OxidbError::SqlParsing(format!(
            "'{table_name}' specifies {} column aliases, got {}",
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

fn execute_body<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    backend: &ScanBackend<'_, S>,
    body: &QueryBody,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
    outer: Option<&OuterScope<'_>>,
    view_depth: usize,
) -> Result<TableData, OxidbError> {
    match body {
        QueryBody::Select(stmt) => {
            execute_select(backend, stmt, params, ctes, &[], outer, view_depth)
        }
        QueryBody::SetOp { kind, left, right } => {
            let lhs = execute_body(backend, left, params, ctes, outer, view_depth)?;
            let rhs = execute_body(backend, right, params, ctes, outer, view_depth)?;
            apply_set_op(*kind, lhs, rhs)
        }
    }
}

fn execute_select<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    backend: &ScanBackend<'_, S>,
    stmt: &SelectStmt,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
    outer_order_by: &[OrderItem],
    outer: Option<&OuterScope<'_>>,
    view_depth: usize,
) -> Result<TableData, OxidbError> {
    let filter_hint = if stmt.joins.is_empty()
        && stmt.where_clause.as_ref().is_some_and(|w| !expr_has_subquery(w))
    {
        stmt.where_clause.as_ref()
    } else {
        None
    };
    let mut current = match &stmt.from {
        None => TableData { layout: Vec::new(), rows: vec![EvalRow::new(Vec::new())] },
        Some(src) => load_source(backend, src, filter_hint, params, ctes, outer, view_depth)?,
    };
    for join in &stmt.joins {
        let load = |scope: Option<&OuterScope<'_>>| {
            load_source(backend, &join.source, None, params, ctes, scope, view_depth)
        };
        current = if join.lateral {
            super::join_keys::lateral(current, join, params, load)?
        } else if let Some(keys) = &join.using {
            super::join_keys::using(current, load(outer)?, join.kind, keys)?
        } else {
            execute_join(join.kind, current, load(outer)?, join.on.as_ref(), params)?
        };
    }

    let runner = |sub: &ExtQuery, sub_outer: Option<&OuterScope<'_>>| {
        execute_query_with_backend(backend, sub, params, ctes, sub_outer, view_depth)
    };

    if let Some(cond) = &stmt.where_clause {
        if expr_has_subquery(cond) {
            let mut kept = Vec::new();
            for row in current.rows {
                let mut ctx = EvalCtx::new(&current.layout, row.cells(), params);
                ctx.outer = outer;
                ctx.subquery_runner = Some(&runner);
                if eval_predicate(cond, &ctx)? {
                    kept.push(row);
                }
            }
            current.rows = kept;
        } else {
            let layout = &current.layout;
            let flags: Vec<Result<bool, OxidbError>> = current.rows.par().map_collect(|row| {
                let mut ctx = EvalCtx::new(layout, row.cells(), params);
                ctx.outer = outer;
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
    }

    let effective_order = if outer_order_by.is_empty() { &stmt.order_by } else { outer_order_by };
    let has_agg = stmt.grouping_sets.is_some()
        || !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || stmt
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if expr_has_agg(expr)))
        || effective_order.iter().any(|o| expr_has_agg(&o.expr));

    let mut out = if has_agg {
        project_grouped(
            &current,
            stmt,
            params,
            if stmt.distinct { &[] } else { effective_order },
            outer,
            Some(&runner),
        )?
    } else {
        project_flat(
            &current,
            &stmt.items,
            params,
            if stmt.distinct { &[] } else { effective_order },
            outer,
            Some(&runner),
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

fn load_source<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    backend: &ScanBackend<'_, S>,
    source: &TableSource,
    filter_hint: Option<&ScalarExpr>,
    params: &[DataType],
    ctes: &HashMap<String, TableData>,
    outer: Option<&OuterScope<'_>>,
    view_depth: usize,
) -> Result<TableData, OxidbError> {
    let mut data = match &source.kind {
        SourceKind::Subquery(sub) => {
            execute_query_with_backend(backend, sub, params, ctes, outer, view_depth)?
        }
        SourceKind::Table(name) => {
            if name.split_once('.').is_some_and(|(prefix, _)| {
                prefix.eq_ignore_ascii_case("information_schema")
                    || prefix.eq_ignore_ascii_case("pg_catalog")
            }) {
                let (schemas, views) = backend.catalog_metadata()?;
                materialize_information_schema(name, &schemas, &views)
                    .ok_or_else(|| OxidbError::TableNotFound(name.clone()))?
            } else if let Some(cte) = ctes.get(&name.to_ascii_lowercase()) {
                cte.clone()
            } else {
                match backend.scan_table(name, filter_hint, params) {
                    Ok(tbl) => tbl,
                    Err(OxidbError::TableNotFound(_)) => {
                        let Some(view) = backend.view_meta(name)? else {
                            return Err(OxidbError::TableNotFound(name.clone()));
                        };
                        if view_depth >= MAX_VIEW_DEPTH {
                            return Err(OxidbError::Execution(
                                "Maximum view nesting depth exceeded (possible cycle)".into(),
                            ));
                        }
                        let mut vdata = if let Some(rows) = view.materialized {
                            let layout = view
                                .columns
                                .iter()
                                .map(|n| ColInfo::new(None, n.clone()))
                                .collect();
                            let mut values = Vec::with_capacity(rows.len());
                            for row in rows {
                                if row.len() != view.columns.len() {
                                    return Err(OxidbError::Storage(
                                        "Invalid materialized view row".into(),
                                    ));
                                }
                                values.push(EvalRow(row));
                            }
                            TableData { layout, rows: values }
                        } else {
                            let vtokens = tokenize(&view.query_sql)?;
                            let mut vcursor = Cursor::new(&vtokens);
                            let vquery = vcursor.parse_query()?;
                            vcursor.finish()?;
                            execute_query_with_backend(
                                backend,
                                &vquery,
                                params,
                                ctes,
                                outer,
                                view_depth + 1,
                            )?
                        };
                        rename_or_tag(&mut vdata, &view.columns, &view.name)?;
                        vdata
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    };
    if let SourceKind::Table(name) = &source.kind {
        if let Some((_, table)) = name.split_once('.') {
            for col in &mut data.layout {
                col.table = Some(table.to_owned());
            }
        }
    }
    if let Some(alias) = &source.alias {
        for col in &mut data.layout {
            col.table = Some(alias.clone());
        }
    }
    Ok(data)
}
