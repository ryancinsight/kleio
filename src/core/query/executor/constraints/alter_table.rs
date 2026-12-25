//! Transactional `ALTER TABLE` (`ADD/DROP/RENAME COLUMN`, `RENAME TO`,
//! `ADD/DROP CONSTRAINT`).

use super::ddl_parser::AlterAction;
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
                put_raw_key(executor, rk, encode_row_map(rmap)?)?;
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
                put_raw_key(executor, rk, encode_row_map(rmap)?)?;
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
                put_raw_key(executor, rk, encode_row_map(rmap)?)?;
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
                put_raw_key(executor, new_rk, encode_row_map(rmap)?)?;
            }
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
    let key = super::super::QueryExecutor::<S>::schema_key(table);
    let bytes = serde_json::to_vec(schema).map_err(OxidbError::Json)?;
    put_raw_key(executor, key, bytes)
}
