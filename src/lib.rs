#![forbid(unsafe_code)]
#![deny(clippy::panic)]

//! Kleio, an experimental embedded relational database.
//!
//! [`Connection::open_transactional`] opens the durable profile. The other
//! constructors open the legacy prototype, which is not qualified for
//! production use. The repository's `docs/` states the limits of both.
//!
//! ## Quick Start
//!
//! ```rust
//! use kleio::{Connection, QueryResult, Value};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Use an isolated database; the directory lives as long as the connection.
//! let directory = tempfile::tempdir()?;
//! let mut conn = Connection::open(directory.path().join("my_database.db"))?;
//!
//! conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")?;
//! conn.execute("INSERT INTO users VALUES (1, 'Alice', 30)")?;
//!
//! let QueryResult::Data(result) = conn.query("SELECT name FROM users WHERE age > 25")? else {
//!     return Err("expected query rows".into());
//! };
//! assert_eq!(result.rows[0].values, vec![Value::Text("Alice".into())]);
//! # Ok(())
//! # }
//! ```

pub mod api;
pub mod core;
pub mod wasm;

// Public API exports
pub use crate::core::common::types::Value;
pub use api::{
    AsyncConnection, AsyncSnapshotReader, CheckpointReceipt, CommittedSnapshot, Connection,
    DecimalIndexSnapshot, LegacyMigrationReceipt, QueryResult, Row, SnapshotReader,
    VendorMigrationReceipt, VendorMigrationReceiptV2, VendorTableReceiptV2,
};

// Core module exports for advanced users
pub use crate::core::common::OxidbError;

// Compatibility layer for legacy examples
pub use api::Oxidb;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_connection_basic_operations() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Test connection creation
        let mut conn = Connection::open(&db_path).expect("Failed to create connection");

        // Test table creation
        conn.execute("CREATE TABLE test (id INTEGER PRIMARY KEY, value TEXT)")
            .expect("Failed to create table");

        // Test insertion
        conn.execute("INSERT INTO test (id, value) VALUES (1, 'hello')")
            .expect("Failed to insert data");

        // Test query
        let result = conn.query("SELECT * FROM test WHERE id = 1").expect("Failed to query data");
        match result {
            crate::QueryResult::Data(ds) => {
                assert!(!ds.rows.is_empty());
                assert_eq!(ds.rows.len(), 1);
            }
            other => panic!("Unexpected result: {:?}", other),
        }
    }

    #[test]
    fn test_transaction_rollback() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test_tx.db");

        let mut conn = Connection::open(&db_path).expect("Failed to create connection");

        conn.execute("CREATE TABLE test (id INTEGER PRIMARY KEY, value TEXT)")
            .expect("Failed to create table");

        // Start transaction
        conn.execute("BEGIN").expect("Failed to begin transaction");

        // Insert data
        conn.execute("INSERT INTO test (id, value) VALUES (1, 'test')")
            .expect("Failed to insert data");

        // Rollback
        conn.execute("ROLLBACK").expect("Failed to rollback");

        // Verify data was not persisted
        let result = conn.query("SELECT * FROM test").expect("Failed to query data");
        match result {
            crate::QueryResult::Data(ds) => {
                assert!(ds.rows.is_empty());
                assert_eq!(ds.rows.len(), 0);
            }
            other => panic!("Unexpected result: {:?}", other),
        }
    }
}
