// src/core/wal/mod.rs

/// Maximum serialized logical record length, excluding the four-byte frame prefix.
const MAX_RECORD_SIZE: u32 = 1_000_000;

pub mod log_manager;
pub mod log_record;
pub mod reader;
pub mod writer;

pub use log_manager::LogManager;
// Updated to remove LogSequenceNumber and TransactionId as they are now sourced from common::types directly or through log_record's own imports.
// PageType, ActiveTransactionInfo, DirtyPageInfo are still defined in log_record.
pub use log_record::{ActiveTransactionInfo, DirtyPageInfo, LogRecord, PageType};
pub use reader::{WalReader, WalReaderConfig, WalReaderError, WalRecordIterator, WalStatistics};
pub use writer::{WalWriter, WalWriterConfig};
