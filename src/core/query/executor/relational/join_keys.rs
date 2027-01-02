//! USING and NATURAL coalesce only the public join keys. Each side's original
//! cells remain accessible to qualified references and qualified stars.
use super::ast::{EvalRow, JoinKind, JoinSpec, SourceKind};
use super::engine::TableData;
use super::eval::{eval_predicate, resolve_column_index, ColInfo, EvalCtx};
use super::join::{canonicalize_value, execute_join, CanonicalJoinKey};
use super::subquery::OuterScope;
use crate::core::common::OxidbError;
use crate::core::types::DataType;
use std::collections::HashMap;

fn using_key<'a>(
    row: &'a EvalRow,
    pairs: &[(usize, usize)],
    lhs: bool,
) -> Option<Vec<CanonicalJoinKey<'a>>> {
    pairs.iter().map(|&(a, b)| canonicalize_value(&row.cells()[if lhs { a } else { b }])).collect()
}

pub(super) fn using(
    mut left: TableData,
    mut right: TableData,
    kind: JoinKind,
    names: &[String],
) -> Result<TableData, OxidbError> {
    let mut pairs = Vec::new();
    let mut layout = Vec::new();
    let mut add = |name: &str| -> Result<(), OxidbError> {
        let a = resolve_column_index(&left.layout, None, name)?;
        let b = resolve_column_index(&right.layout, None, name)?;
        if pairs.contains(&(a, b)) {
            return Err(OxidbError::SqlParsing(format!("Duplicate USING column '{name}'")));
        }
        pairs.push((a, b));
        layout.push(ColInfo::new(None, left.layout[a].name.clone()));
        Ok(())
    };
    if names.is_empty() {
        for col in &left.layout {
            if !col.qualified_only
                && right.layout.iter().any(|other| {
                    !other.qualified_only && col.name.eq_ignore_ascii_case(&other.name)
                })
            {
                add(&col.name)?;
            }
        }
    } else {
        for name in names {
            add(name)?;
        }
    }
    if pairs.is_empty() {
        return execute_join(kind, left, right, None, &[]);
    }
    for &(a, b) in &pairs {
        left.layout[a].qualified_only = true;
        right.layout[b].qualified_only = true;
    }
    let left_len = left.layout.len();
    let right_len = right.layout.len();
    layout.extend(left.layout);
    layout.extend(right.layout);
    let mut map = HashMap::<_, Vec<usize>>::with_capacity(right.rows.len());
    for (i, row) in right.rows.iter().enumerate() {
        if let Some(k) = using_key(row, &pairs, false) {
            map.entry(k).or_default().push(i);
        }
    }
    let mut rows = Vec::new();
    let mut matched = vec![false; right.rows.len()];
    let mut emit = |l: Option<&EvalRow>, r: Option<&EvalRow>| {
        let mut cells = Vec::with_capacity(layout.len());
        for &(a, b) in &pairs {
            let value = l.map(|row| &row.cells()[a]).or_else(|| r.map(|row| &row.cells()[b]));
            cells.push(value.cloned().unwrap_or(DataType::Null));
        }
        for (row, width) in [(l, left_len), (r, right_len)] {
            if let Some(row) = row {
                cells.extend_from_slice(row.cells());
            } else {
                cells.resize(cells.len() + width, DataType::Null);
            }
        }
        rows.push(EvalRow::new(cells));
    };
    for l in &left.rows {
        if let Some(hits) = using_key(l, &pairs, true).and_then(|k| map.get(&k)) {
            for &i in hits {
                matched[i] = true;
                emit(Some(l), Some(&right.rows[i]));
            }
        } else if matches!(kind, JoinKind::Left | JoinKind::Full) {
            emit(Some(l), None);
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        for (i, row) in right.rows.iter().enumerate() {
            if !matched[i] {
                emit(None, Some(row));
            }
        }
    }
    Ok(TableData { layout, rows })
}

pub(super) fn lateral(
    left: TableData,
    join: &JoinSpec,
    params: &[DataType],
    load: impl Fn(Option<&OuterScope<'_>>) -> Result<TableData, OxidbError>,
) -> Result<TableData, OxidbError> {
    if !matches!(join.source.kind, SourceKind::Subquery(_))
        || join.using.is_some()
        || matches!(join.kind, JoinKind::Right | JoinKind::Full)
    {
        return Err(OxidbError::SqlParsing(
            "Expected CROSS, INNER or LEFT JOIN LATERAL subquery".into(),
        ));
    }
    let mut layout = left.layout.clone();
    let mut rows = Vec::new();
    if left.rows.is_empty() {
        let empty = vec![DataType::Null; layout.len()];
        layout.extend(load(Some(&OuterScope { layout: &left.layout, row: &empty }))?.layout);
    }
    for (i, l) in left.rows.iter().enumerate() {
        let right = load(Some(&OuterScope { layout: &left.layout, row: l.cells() }))?;
        if i == 0 {
            layout.extend(right.layout);
        }
        let before = rows.len();
        for r in right.rows {
            let mut cells = Vec::with_capacity(layout.len());
            cells.extend_from_slice(l.cells());
            cells.extend(r.into_boxed().into_vec());
            if let Some(cond) = &join.on {
                if !eval_predicate(cond, &EvalCtx::new(&layout, &cells, params))? {
                    continue;
                }
            }
            rows.push(EvalRow::new(cells));
        }
        if before == rows.len() && join.kind == JoinKind::Left {
            let mut cells = l.cells().to_vec();
            cells.resize(layout.len(), DataType::Null);
            rows.push(EvalRow::new(cells));
        }
    }
    Ok(TableData { layout, rows })
}
