//! Transactional `ALTER TABLE` (`ADD/DROP/RENAME COLUMN`, `RENAME TO`,
//! `ADD/DROP CONSTRAINT`).

use super::ddl_parser::{AlterAction, ColumnChange};
use super::foreign_key::{delete_raw_key, put_raw_key};
use super::row_codec::encode_row_map;
use super::validate::{eval_default_expr, scan_table_maps, validate_row_constraints};
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::constraints::TableConstraint;
use crate::core::types::DataType;

pub(super) fn exec_alter_table<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    action: AlterAction,
) -> Result<(), OxidbError> {
    let Some(schema_arc) = executor.get_table_schema(table)? else {
        return Err(OxidbError::TableNotFound(table.to_owned()));
    };
    let mut schema = (*schema_arc).clone();
    match action {
        AlterAction::Change { column, change } => {
            let pos = schema
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&column))
                .ok_or_else(|| OxidbError::InvalidInput {
                    message: format!("Unknown column '{column}'"),
                })?;
            let name = schema.columns[pos].name.clone();
            let primary = schema.primary_key_columns().contains(&name.as_str());
            match change {
                ColumnChange::Nullable(nullable) => {
                    if nullable && (primary || schema.columns[pos].sequence.is_some()) {
                        return Err(OxidbError::ConstraintViolation(
                            "Cannot drop NOT NULL on primary or generated column".into(),
                        ));
                    }
                    if !nullable
                        && scan_table_maps(executor, table)?.iter().any(|(_, row)| {
                            matches!(row.get(name.as_bytes()), None | Some(DataType::Null))
                        })
                    {
                        return Err(OxidbError::ConstraintViolation(format!(
                            "Existing NULL in {table}.{name}"
                        )));
                    }
                    schema.columns[pos].is_nullable = nullable;
                }
                ColumnChange::Default(sql) => {
                    if schema.columns[pos].sequence.is_some() {
                        return Err(OxidbError::ConstraintViolation(
                            "Cannot change generated column default".into(),
                        ));
                    }
                    if let Some(expr) = &sql {
                        super::super::parity_types::coerce_and_validate(
                            &schema.columns[pos].data_type,
                            eval_default_expr(expr)?,
                            table,
                            &name,
                        )?;
                    }
                    schema.columns[pos].default_expr = sql;
                }
                ColumnChange::Type(kind) => {
                    if primary
                        || schema.columns[pos].is_unique
                        || schema.columns[pos].sequence.is_some()
                        || super::indexes::table_indexes(executor, table)?
                            .iter()
                            .any(|m| m.columns.iter().any(|s| s.eq_ignore_ascii_case(&name)))
                        || schema.constraints.iter().any(|c| {
                            matches!(
                                c,
                                TableConstraint::ForeignKey(_) | TableConstraint::Unique { .. }
                            )
                        })
                        || !super::foreign_key::referencing_fks(executor, table)?.is_empty()
                    {
                        return Err(OxidbError::NotImplemented {
                            feature: "Changing a key or referenced column type".into(),
                        });
                    }
                    if let Some(expr) = &schema.columns[pos].default_expr {
                        super::super::parity_types::coerce_and_validate(
                            &kind,
                            eval_default_expr(expr)?,
                            table,
                            &name,
                        )?;
                    }
                    schema.columns[pos].data_type = kind;
                    let mut rows = scan_table_maps(executor, table)?;
                    // Keys are unchanged. Revalidate values and CHECKs without
                    // rescanning the primary key set per row.
                    for (_, row) in &mut rows {
                        super::validate::validate_row_values(table, &schema, row)?;
                        for constraint in &schema.constraints {
                            if let TableConstraint::Check { expr_sql, .. } = constraint {
                                if !super::validate::eval_check_3vl(expr_sql, &schema, row)? {
                                    return Err(OxidbError::ConstraintViolation(
                                        "CHECK failed after ALTER TYPE".into(),
                                    ));
                                }
                            }
                        }
                    }
                    for (key, row) in rows {
                        put_raw_key(executor, key, encode_row_map(&row)?)?;
                    }
                }
            }
            save_schema(executor, table, &schema)?;
        }
        AlterAction::AddColumn(col) => {
            if schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(&col.name)) {
                return Err(OxidbError::AlreadyExists { name: format!("Column '{}'", col.name) });
            }
            let default_val = match &col.default_expr {
                Some(sql) => eval_default_expr(sql)?,
                None => DataType::Null,
            };
            let coerced = super::super::parity_types::coerce_and_validate(
                &col.data_type,
                default_val,
                table,
                &col.name,
            )?;
            if !col.is_nullable && matches!(coerced, DataType::Null) {
                let existing = scan_table_maps(executor, table)?;
                if !existing.is_empty() {
                    return Err(OxidbError::ConstraintViolation(format!(
                        "Cannot ADD NOT NULL column '{}' without DEFAULT to non-empty table",
                        col.name
                    )));
                }
            }
            let rows = scan_table_maps(executor, table)?;
            schema.columns.push(col.clone());
            save_schema(executor, table, &schema)?;
            for (rk, mut rmap) in rows {
                rmap.insert(col.name.as_bytes().to_vec(), coerced.clone());
                put_raw_key(executor, rk, encode_row_map(&rmap)?)?;
            }
        }
        AlterAction::DropColumn { name, if_exists } => {
            let Some(pos) = schema.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&name))
            else {
                if if_exists {
                    return Ok(());
                }
                return Err(OxidbError::InvalidInput {
                    message: format!("Column '{name}' not found in '{table}'"),
                });
            };
            let col = schema.columns.remove(pos);
            let rows = scan_table_maps(executor, table)?;
            save_schema(executor, table, &schema)?;
            for (rk, mut rmap) in rows {
                rmap.remove(col.name.as_bytes());
                put_raw_key(executor, rk, encode_row_map(&rmap)?)?;
            }
        }
        AlterAction::RenameColumn { old, new } => {
            let Some(col) = schema.columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(&old))
            else {
                return Err(OxidbError::InvalidInput {
                    message: format!("Column '{old}' not found in '{table}'"),
                });
            };
            let old_key = col.name.as_bytes().to_vec();
            col.name = new.clone();
            let rows = scan_table_maps(executor, table)?;
            save_schema(executor, table, &schema)?;
            for (rk, mut rmap) in rows {
                if let Some(v) = rmap.remove(&old_key) {
                    rmap.insert(new.as_bytes().to_vec(), v);
                }
                put_raw_key(executor, rk, encode_row_map(&rmap)?)?;
            }
        }
        AlterAction::RenameTable(new_name) => {
            if executor.get_table_schema(&new_name)?.is_some() {
                return Err(OxidbError::AlreadyExists { name: format!("Table '{new_name}'") });
            }
            let rows = scan_table_maps(executor, table)?;
            let old_schema_key = super::super::QueryExecutor::<S>::schema_key(table);
            save_schema(executor, &new_name, &schema)?;
            delete_raw_key(executor, &old_schema_key)?;
            for (rk, rmap) in rows {
                let new_rk = super::row_codec::encode_row_key(&new_name, &schema, &rmap)?;
                delete_raw_key(executor, &rk)?;
                put_raw_key(executor, new_rk, encode_row_map(&rmap)?)?;
            }
        }
        AlterAction::AddConstraint(TableConstraint::PrimaryKey(mut cols)) => {
            if !schema.primary_key_columns().is_empty() {
                return Err(OxidbError::ConstraintViolation("Multiple primary keys".into()));
            }
            let single = cols.len() == 1;
            let mut seen = std::collections::HashSet::new();
            for name in &mut cols {
                let col = schema
                    .columns
                    .iter_mut()
                    .find(|col| col.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| OxidbError::InvalidInput {
                        message: format!("Unknown column '{name}'"),
                    })?;
                if !seen.insert(col.name.clone()) {
                    return Err(OxidbError::SqlParsing("Duplicate key column".into()));
                }
                name.clone_from(&col.name);
                col.is_nullable = false;
                col.is_primary_key = single;
                col.is_unique |= single;
            }
            schema.constraints.push(TableConstraint::PrimaryKey(cols));
            let rows = scan_table_maps(executor, table)?;
            let mut keys = std::collections::HashSet::with_capacity(rows.len());
            for (_, row) in &rows {
                if !keys.insert(super::row_codec::encode_row_key(table, &schema, row)?) {
                    return Err(OxidbError::ConstraintViolation("Duplicate primary key".into()));
                }
            }
            // Existing cached row locators refer to the old UUID keys.
            executor.index_cache_valid = false;
            for (old, row) in rows {
                let new = super::row_codec::encode_row_key(table, &schema, &row)?;
                delete_raw_key(executor, &old)?;
                put_raw_key(executor, new, encode_row_map(&row)?)?;
            }
            save_schema(executor, table, &schema)?;
        }
        AlterAction::AddConstraint(constraint) => {
            let mut candidate = schema.clone();
            candidate.constraints.push(constraint);
            // Revalidate every existing row before committing the new constraint.
            let rows = scan_table_maps(executor, table)?;
            for (rk, mut rmap) in rows {
                validate_row_constraints(executor, table, &candidate, &mut rmap, Some(&rk))?;
            }
            save_schema(executor, table, &candidate)?;
        }
        AlterAction::DropConstraint { name, if_exists } => {
            let before = schema.constraints.len();
            schema.constraints.retain(|c| {
                let cname = match c {
                    TableConstraint::Unique { name, .. } | TableConstraint::Check { name, .. } => {
                        name.as_deref()
                    }
                    TableConstraint::ForeignKey(fk) => fk.name.as_deref(),
                    TableConstraint::PrimaryKey(_) => None,
                };
                cname.is_none_or(|n| !n.eq_ignore_ascii_case(&name))
            });
            if schema.constraints.len() == before {
                if if_exists {
                    return Ok(());
                }
                return Err(OxidbError::InvalidInput {
                    message: format!("Constraint '{name}' not found on '{table}'"),
                });
            }
            save_schema(executor, table, &schema)?;
        }
    }
    Ok(())
}

fn save_schema<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    executor: &mut super::super::QueryExecutor<S>,
    table: &str,
    schema: &crate::core::types::Schema,
) -> Result<(), OxidbError> {
    super::super::profile_rows::validate_profile_schema_flags(
        table,
        &schema.columns,
        executor.decimal_profile,
        true,
    )?;
    let key = super::super::QueryExecutor::<S>::schema_key(table);
    let bytes = serde_json::to_vec(schema).map_err(OxidbError::Json)?;
    put_raw_key(executor, key, bytes)
}
