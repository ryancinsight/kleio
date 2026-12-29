//! Session relations never enter the store, catalog, or WAL. Only mutations
//! under an explicit transaction retain an inverse. Markers stay constant size.
use super::relational::{ast::EvalRow, eval::ColInfo, TableData};
use super::QueryExecutor;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::types::{schema::ColumnDef, Schema};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug)]
struct Table {
    schema: Arc<Schema>,
    data: TableData,
}

#[derive(Debug)]
enum Inverse {
    Remove,
    Restore(Box<Table>),
    Truncate(usize),
}

#[derive(Debug, Default)]
pub(super) struct Tables {
    tables: HashMap<String, Table>,
    undo: Vec<(usize, String, Inverse)>,
}

impl Tables {
    pub(super) fn contains(&self, name: &str) -> bool {
        self.tables.contains_key(name)
    }
    pub(super) fn get(&self, name: &str) -> Option<&TableData> {
        self.tables.get(name).map(|t| &t.data)
    }
    pub(super) fn schema(&self, name: &str) -> Option<Arc<Schema>> {
        self.tables.get(name).map(|t| Arc::clone(&t.schema))
    }

    pub(super) fn remove(&mut self, name: &str, depth: Option<usize>) {
        if let Some((key, table)) = self.tables.remove_entry(name) {
            if let Some(d) = depth {
                self.undo.push((d, key, Inverse::Restore(Box::new(table))));
            }
        }
    }
    pub(super) fn append(
        &mut self,
        name: &str,
        rows: Vec<EvalRow>,
        depth: Option<usize>,
    ) -> Result<(), OxidbError> {
        let entry =
            self.tables.get_mut(name).ok_or_else(|| OxidbError::TableNotFound(name.to_owned()))?;
        if let Some(d) = depth {
            self.undo.push((d, name.to_owned(), Inverse::Truncate(entry.data.rows.len())));
        }
        entry.data.rows.extend(rows);
        Ok(())
    }
    pub(super) fn release(&mut self, depth: usize) {
        for (d, _, _) in self.undo.iter_mut().rev().take_while(|entry| entry.0 > depth) {
            *d = depth;
        }
    }
    pub(super) fn rollback(&mut self, depth: usize) {
        while self.undo.last().is_some_and(|e| e.0 >= depth) {
            let Some((_, name, op)) = self.undo.pop() else { break };
            match op {
                Inverse::Remove => {
                    self.tables.remove(&name);
                }
                Inverse::Restore(table) => {
                    self.tables.insert(name, *table);
                }
                Inverse::Truncate(len) => {
                    if let Some(table) = self.tables.get_mut(&name) {
                        table.data.rows.truncate(len);
                    }
                }
            }
        }
    }
    pub(super) fn finish(&mut self, commit: bool) {
        if commit {
            self.undo.clear();
        } else {
            self.rollback(0);
        }
    }
}

pub(super) fn depth<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &QueryExecutor<S>,
) -> Option<usize> {
    exec.transaction_manager.current_active_transaction_id().map(|_| exec.savepoints.len())
}

pub(super) fn create<S: KeyValueStore<Vec<u8>, Vec<u8>> + Send + Sync + 'static>(
    exec: &mut QueryExecutor<S>,
    name: String,
    optional: bool,
    columns: Vec<ColumnDef>,
    mut rows: Vec<EvalRow>,
) -> Result<(), OxidbError> {
    if name.contains('.')
        || columns.is_empty()
        || columns.iter().any(|c| {
            c.is_unique
                || c.is_primary_key
                || c.is_auto_increment
                || c.sequence.is_some()
                || c.check_expr.is_some()
        })
    {
        return Err(OxidbError::NotImplemented {
            feature: "Temporary tables require unqualified names and simple columns".into(),
        });
    }
    if exec.temporary.contains(&name)
        || exec.get_table_schema(&name)?.is_some()
        || exec.get(&format!("sys:view:{}", name.to_ascii_lowercase()).into_bytes())?.is_some()
    {
        if optional {
            return Ok(());
        }
        return Err(OxidbError::AlreadyExists { name });
    }
    let mut layout = Vec::with_capacity(columns.len());
    for (i, col) in columns.iter().enumerate() {
        if columns[..i].iter().any(|c| c.name.eq_ignore_ascii_case(&col.name)) {
            return Err(OxidbError::AlreadyExists { name: col.name.clone() });
        }
        layout.push(ColInfo::new(Some(name.clone()), col.name.clone()));
    }
    for row in &mut rows {
        for (cell, col) in row.cells_mut().iter_mut().zip(&columns) {
            *cell = super::parity_types::coerce_and_validate(
                &col.data_type,
                std::mem::replace(cell, crate::core::types::DataType::Null),
                &name,
                &col.name,
            )?;
        }
    }
    if let Some(d) = depth(exec) {
        exec.temporary.undo.push((d, name.clone(), Inverse::Remove));
    }
    exec.temporary.tables.insert(
        name,
        Table {
            schema: Arc::new(Schema::with_constraints(columns, Vec::new())),
            data: TableData { layout, rows },
        },
    );
    Ok(())
}
