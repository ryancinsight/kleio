//! Compatibility re-export of [`crate::core::vector::search`].
//!
//! All contiguous vector search operations live in [`crate::core::vector::search`]
//! and delegate directly to [`crate::core::vector::similarity`] (`hermes-simd`)
//! and `moirai-parallel`.

pub use crate::core::vector::search::*;
