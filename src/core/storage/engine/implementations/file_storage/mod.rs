//! Module for the `SimpleFileKvStore` implementation.

mod persistence; // Will be pub(super)
mod recovery;
pub(crate) use recovery::{ObservedWal, MAX_OBSERVER_WAL_BYTES};
pub mod store; // Will be pub(super)

pub use store::SimpleFileKvStore;
