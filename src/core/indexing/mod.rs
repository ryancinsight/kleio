pub mod blink_tree; // Blink tree implementation
pub mod btree;
pub mod decimal_key;
pub(crate) mod decimal_snapshot;
pub mod hash;
pub mod hnsw; // HNSW (Hierarchical Navigable Small World) implementation
pub mod manager;
pub mod primary_keys;
pub mod traits;

// Re-export specific, non-conflicting types
pub use self::blink_tree::BlinkTreeIndex;
pub use self::btree::BPlusTreeIndex;
pub use self::hash::HashIndex;
pub use self::hnsw::HnswIndex;
pub use self::manager::IndexManager;
pub use self::primary_keys::PrimaryKeyList;

/// Page identifier or offset used by disk-backed indexing trees.
pub type PageId = u64;
