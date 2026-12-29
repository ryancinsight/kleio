//! SQL Parser module.

mod core;
mod cursor;
pub(crate) use cursor::Cursor;
mod expression;
mod predicate;
mod statement;
// Potentially other modules for specific grammar rules if needed in future.

pub use core::SqlParser;
