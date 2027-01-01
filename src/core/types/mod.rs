// src/core/types/mod.rs

use serde::{Deserialize, Serialize};
use serde_json; // For JsonBlob
use serde_with::serde_as;
use std::collections::HashMap;

// Re-export ID types from their actual location in common::types::ids
pub use crate::core::common::types::ids::{PageId, SlotId, TransactionId};

// Re-export common types from the common module
pub use crate::core::common::types::{ColumnDef, ColumnType, Lsn, Row, Schema, Value};

/// Maximum recursion depth for JSON comparison to prevent stack overflow
const MAX_JSON_RECURSION_DEPTH: usize = 1000;

/// Maximum string size for JSON comparison fallback (10KB limit)
const MAX_JSON_STRING_SIZE: usize = 10_000;

pub mod constraints;
pub mod schema;

// Re-export the modules for direct access if needed
pub mod column_type {
    pub use crate::core::common::types::column_type::*;
}

pub mod value {
    pub use crate::core::common::types::value::*;
}

pub mod ids {
    pub use crate::core::common::types::ids::*;
}

pub mod row {
    pub use crate::core::common::types::row::*;
}

mod json_safe_map;
pub(crate) use json_safe_map::serialize_json_map;
use json_safe_map::MapCodec;
#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonSafeMap(
    // Ensures keys (Vec<u8>) are serialized/deserialized as Base64 strings with standard padding.
    // Values (DataType) use their existing Serialize/Deserialize impls via `Same`.
    #[serde_as(as = "MapCodec")] pub HashMap<Vec<u8>, DataType>,
);

// Legacy DataType for compatibility with existing code
// This will be gradually migrated to use CommonDataType and Value
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DataType {
    Integer(i64),
    String(String),
    Boolean(bool),
    Float(OrderedFloat), // Added Float variant with ordering
    Null,                // Added Null variant
    Map(JsonSafeMap),    // Changed to use JsonSafeMap
    JsonBlob(JsonValue),
    RawBytes(Vec<u8>),          // Added RawBytes variant
    Vector(HashableVectorData), // Added Vector variant
    // Potentially other types like Timestamp, etc. could be added later
    Decimal(crate::core::common::types::Decimal),
    Date(crate::core::common::types::SqlDate),
    Time(crate::core::common::types::SqlTime),
    Timestamp(crate::core::common::types::SqlTimestamp),
    TimestampTz(crate::core::common::types::SqlTimestampTz),
    Interval(crate::core::common::types::SqlInterval),
    Uuid([u8; 16]),
}

/// An `f64` with a total order: every NaN equals every other and follows all
/// numbers, and the two zeros are equal. Equality and hashing agree with it.
///
/// Finite values serialize as ordinary JSON numbers so existing on-disk files
/// remain byte-for-byte compatible; non-finite values serialize as canonical
/// `"NaN"`, `"Infinity"`, and `"-Infinity"` strings so they round-trip instead
/// of degenerating to JSON `null`.
#[derive(Debug, Clone, Copy)]
pub struct OrderedFloat(pub f64);

impl Serialize for OrderedFloat {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() || self.0.is_finite() {
            serializer.serialize_f64(self.0)
        } else if self.0.is_nan() {
            serializer.serialize_str("NaN")
        } else if self.0.is_sign_positive() {
            serializer.serialize_str("Infinity")
        } else {
            serializer.serialize_str("-Infinity")
        }
    }
}

impl<'de> Deserialize<'de> for OrderedFloat {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !deserializer.is_human_readable() {
            return f64::deserialize(deserializer).map(OrderedFloat);
        }

        struct OrderedFloatVisitor;

        impl serde::de::Visitor<'_> for OrderedFloatVisitor {
            type Value = OrderedFloat;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a finite f64 or \"NaN\"/\"Infinity\"/\"-Infinity\"")
            }

            fn visit_f32<E: serde::de::Error>(self, v: f32) -> Result<Self::Value, E> {
                Ok(OrderedFloat(f64::from(v)))
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OrderedFloat(v))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OrderedFloat(v as f64))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OrderedFloat(v as f64))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v {
                    "NaN" => Ok(OrderedFloat(f64::NAN)),
                    "Infinity" => Ok(OrderedFloat(f64::INFINITY)),
                    "-Infinity" => Ok(OrderedFloat(f64::NEG_INFINITY)),
                    other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                }
            }
        }

        deserializer.deserialize_any(OrderedFloatVisitor)
    }
}

impl Ord for OrderedFloat {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.partial_cmp(&other.0).unwrap_or_else(|| self.0.is_nan().cmp(&other.0.is_nan()))
    }
}

impl PartialOrd for OrderedFloat {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for OrderedFloat {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for OrderedFloat {}

impl std::fmt::Display for OrderedFloat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::hash::Hash for OrderedFloat {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Equal values need equal hashes: one bit pattern for NaN and one for zero.
        let canonical = if self.0.is_nan() { f64::NAN } else { self.0 + 0.0 };
        canonical.to_bits().hash(state);
    }
}

/// Wrapper for serde_json::Value that implements Hash and Eq
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonValue(pub serde_json::Value);

impl std::hash::Hash for JsonValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        use serde_json::Value;

        enum Frame<'a> {
            Array(std::slice::Iter<'a, Value>),
            SortedObject(serde_json::map::Iter<'a>),
            UnsortedObject(std::vec::IntoIter<(&'a str, &'a Value)>),
        }

        impl<'a> Frame<'a> {
            #[inline]
            fn next_item(&mut self) -> Option<(Option<&'a str>, &'a Value)> {
                match self {
                    Self::Array(iter) => iter.next().map(|v| (None, v)),
                    Self::SortedObject(iter) => iter.next().map(|(k, v)| (Some(k.as_str()), v)),
                    Self::UnsortedObject(iter) => iter.next().map(|(k, v)| (Some(k), v)),
                }
            }

            #[inline]
            fn is_empty(&self) -> bool {
                match self {
                    Self::Array(iter) => iter.len() == 0,
                    Self::SortedObject(iter) => iter.len() == 0,
                    Self::UnsortedObject(iter) => iter.len() == 0,
                }
            }
        }

        // Iterative structural hashing avoids call-stack overflow on deep JSON,
        // canonicalizes `-0.0 == 0.0`, stays key-order independent even if
        // `preserve_order` is enabled, and avoids heap allocations for scalars,
        // flat arrays/objects, and tail-nested structures when object keys are
        // already in sorted order (always true for the default BTreeMap map).
        let mut stack: Vec<Frame<'_>> = Vec::new();
        let mut current_frame: Option<Frame<'_>> = None;
        let mut current_val: &Value = &self.0;

        loop {
            let next_frame = match current_val {
                Value::Null => {
                    0u8.hash(state);
                    None
                }
                Value::Bool(b) => {
                    1u8.hash(state);
                    b.hash(state);
                    None
                }
                Value::Number(n) => {
                    2u8.hash(state);
                    json_number::hash(n, state);
                    None
                }
                Value::String(s) => {
                    3u8.hash(state);
                    s.hash(state);
                    None
                }
                Value::Array(arr) => {
                    4u8.hash(state);
                    arr.len().hash(state);
                    if arr.is_empty() {
                        None
                    } else {
                        Some(Frame::Array(arr.iter()))
                    }
                }
                Value::Object(map) => {
                    5u8.hash(state);
                    map.len().hash(state);
                    if map.is_empty() {
                        None
                    } else {
                        let is_sorted = map.len() <= 1 || {
                            let mut keys = map.keys();
                            let mut prev = keys.next().map(String::as_str);
                            let mut sorted = true;
                            for k in keys {
                                if let Some(p) = prev {
                                    if p > k.as_str() {
                                        sorted = false;
                                        break;
                                    }
                                }
                                prev = Some(k.as_str());
                            }
                            sorted
                        };
                        if is_sorted {
                            Some(Frame::SortedObject(map.iter()))
                        } else {
                            let mut entries: Vec<(&str, &Value)> =
                                map.iter().map(|(k, val)| (k.as_str(), val)).collect();
                            entries.sort_unstable_by_key(|(k, _)| *k);
                            Some(Frame::UnsortedObject(entries.into_iter()))
                        }
                    }
                }
            };

            if let Some(child_frame) = next_frame {
                if let Some(parent_frame) = current_frame.replace(child_frame) {
                    if !parent_frame.is_empty() {
                        stack.push(parent_frame);
                    }
                }
            }

            loop {
                if let Some(frame) = current_frame.as_mut() {
                    if let Some((key, val)) = frame.next_item() {
                        if let Some(k) = key {
                            k.hash(state);
                        }
                        current_val = val;
                        break;
                    }
                }
                match stack.pop() {
                    Some(parent) => current_frame = Some(parent),
                    None => return,
                }
            }
        }
    }
}

impl PartialOrd for JsonValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsonValue {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Use a configurable depth limit to prevent stack overflow
        self.cmp_with_depth(other, 0, MAX_JSON_RECURSION_DEPTH)
    }
}

#[path = "json_order/number.rs"]
mod json_number;

impl JsonValue {
    /// Compare JsonValues with recursion depth tracking
    fn cmp_with_depth(
        &self,
        other: &Self,
        current_depth: usize,
        max_depth: usize,
    ) -> std::cmp::Ordering {
        use serde_json::Value;

        // Prevent stack overflow by limiting recursion depth
        if current_depth >= max_depth {
            // Fall back to hash-based comparison for deeply nested structures
            // This is much more efficient than string conversion
            return self.hash_based_comparison(other);
        }

        match (&self.0, &other.0) {
            (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
            (Value::Null, _) => std::cmp::Ordering::Less,
            (_, Value::Null) => std::cmp::Ordering::Greater,
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (Value::Bool(_), _) => std::cmp::Ordering::Less,
            (_, Value::Bool(_)) => std::cmp::Ordering::Greater,
            (Value::Number(a), Value::Number(b)) => json_number::cmp(a, b),
            (Value::Number(_), _) => std::cmp::Ordering::Less,
            (_, Value::Number(_)) => std::cmp::Ordering::Greater,
            (Value::String(a), Value::String(b)) => a.cmp(b),
            (Value::String(_), _) => std::cmp::Ordering::Less,
            (_, Value::String(_)) => std::cmp::Ordering::Greater,
            (Value::Array(a), Value::Array(b)) => {
                // Use iterator combinators for efficient array comparison
                self.compare_arrays_with_iterators(a, b, current_depth, max_depth)
            }
            (Value::Array(_), _) => std::cmp::Ordering::Less,
            (_, Value::Array(_)) => std::cmp::Ordering::Greater,
            (Value::Object(a), Value::Object(b)) => {
                // Use iterator combinators for efficient object comparison
                self.compare_objects_with_iterators(a, b, current_depth, max_depth)
            }
        }
    }

    /// Compare arrays using advanced iterator patterns
    fn compare_arrays_with_iterators(
        &self,
        a: &[serde_json::Value],
        b: &[serde_json::Value],
        current_depth: usize,
        max_depth: usize,
    ) -> std::cmp::Ordering {
        // First compare lengths for early termination
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Equal => {
                // Use iterator combinators to find the first differing element
                a.iter()
                    .zip(b.iter())
                    .map(|(a_item, b_item)| {
                        JsonValue(a_item.clone()).cmp_with_depth(
                            &JsonValue(b_item.clone()),
                            current_depth + 1,
                            max_depth,
                        )
                    })
                    .find(|&ord| ord != std::cmp::Ordering::Equal)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }
            other => other,
        }
    }

    /// Compare objects using advanced iterator patterns and sorting
    fn compare_objects_with_iterators(
        &self,
        a: &serde_json::Map<String, serde_json::Value>,
        b: &serde_json::Map<String, serde_json::Value>,
        current_depth: usize,
        max_depth: usize,
    ) -> std::cmp::Ordering {
        // First compare lengths for early termination
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Equal => {
                // Use iterator combinators to create sorted key-value pairs efficiently
                let a_sorted = self.create_sorted_pairs(a);
                let b_sorted = self.create_sorted_pairs(b);

                // Use iterator combinators to compare sorted pairs
                a_sorted
                    .iter()
                    .zip(b_sorted.iter())
                    .map(|((k1, v1), (k2, v2))| {
                        // First compare keys
                        match k1.cmp(k2) {
                            std::cmp::Ordering::Equal => {
                                // If keys are equal, compare values recursively
                                JsonValue((*v1).clone()).cmp_with_depth(
                                    &JsonValue((*v2).clone()),
                                    current_depth + 1,
                                    max_depth,
                                )
                            }
                            key_ord => key_ord,
                        }
                    })
                    .find(|&ord| ord != std::cmp::Ordering::Equal)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }
            other => other,
        }
    }

    /// Create sorted key-value pairs using iterator combinators
    fn create_sorted_pairs<'a>(
        &self,
        map: &'a serde_json::Map<String, serde_json::Value>,
    ) -> Vec<(&'a String, &'a serde_json::Value)> {
        // Use iterator combinators to collect and sort in one efficient operation
        let mut pairs: Vec<_> = map.iter().collect();
        pairs.sort_unstable_by_key(|(k, _)| *k);
        pairs
    }

    /// Compare JsonValues with custom depth limit (for testing and specialized use cases)
    pub fn cmp_with_custom_depth(&self, other: &Self, max_depth: usize) -> std::cmp::Ordering {
        self.cmp_with_depth(other, 0, max_depth)
    }

    /// Get the nesting depth of a JsonValue using iterators
    pub fn nesting_depth(&self) -> usize {
        self.calculate_depth(&self.0, 0)
    }

    /// Calculate nesting depth using iterator-based approach
    fn calculate_depth(&self, value: &serde_json::Value, current_depth: usize) -> usize {
        use serde_json::Value;

        match value {
            Value::Array(arr) => {
                if arr.is_empty() {
                    current_depth + 1
                } else {
                    // Use iterator combinators to find maximum depth efficiently
                    arr.iter()
                        .map(|item| self.calculate_depth(item, current_depth + 1))
                        .max()
                        .unwrap_or(current_depth + 1)
                }
            }
            Value::Object(obj) => {
                if obj.is_empty() {
                    current_depth + 1
                } else {
                    // Use iterator combinators to find maximum depth efficiently
                    obj.values()
                        .map(|item| self.calculate_depth(item, current_depth + 1))
                        .max()
                        .unwrap_or(current_depth + 1)
                }
            }
            _ => current_depth + 1,
        }
    }

    /// Check if JsonValue exceeds a certain depth threshold
    pub fn exceeds_depth(&self, threshold: usize) -> bool {
        self.check_depth_threshold(&self.0, 0, threshold)
    }

    /// Early-terminating depth check using iterators
    fn check_depth_threshold(
        &self,
        value: &serde_json::Value,
        current_depth: usize,
        threshold: usize,
    ) -> bool {
        use serde_json::Value;

        if current_depth >= threshold {
            return true;
        }

        match value {
            Value::Array(arr) => {
                // Use iterator combinators with early termination
                arr.iter()
                    .any(|item| self.check_depth_threshold(item, current_depth + 1, threshold))
            }
            Value::Object(obj) => {
                // Use iterator combinators with early termination
                obj.values()
                    .any(|item| self.check_depth_threshold(item, current_depth + 1, threshold))
            }
            _ => false,
        }
    }

    /// Create a flattened iterator over all leaf values in the JSON structure
    pub fn leaf_values(&self) -> impl Iterator<Item = &serde_json::Value> + '_ {
        JsonLeafIterator::new(&self.0)
    }

    /// Create an iterator over all key paths in the JSON structure
    pub fn key_paths(&self) -> impl Iterator<Item = String> + '_ {
        JsonPathIterator::new(&self.0)
    }

    /// Hash-based comparison for deeply nested structures
    /// This is much more efficient than string conversion for large JSON values
    fn hash_based_comparison(&self, other: &Self) -> std::cmp::Ordering {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        // First try a fast hash comparison
        let mut hasher1 = DefaultHasher::new();
        let mut hasher2 = DefaultHasher::new();

        // Use the existing Hash implementation for JsonValue
        self.hash(&mut hasher1);
        other.hash(&mut hasher2);

        let hash1 = hasher1.finish();
        let hash2 = hasher2.finish();

        match hash1.cmp(&hash2) {
            std::cmp::Ordering::Equal => {
                // Hash collision or truly equal - fall back to size-limited string comparison
                self.size_limited_string_comparison(other)
            }
            other_ordering => other_ordering,
        }
    }

    /// Size-limited string comparison as final fallback
    /// Limits the string representation to prevent excessive memory usage
    fn size_limited_string_comparison(&self, other: &Self) -> std::cmp::Ordering {
        let self_str = self.to_limited_string(MAX_JSON_STRING_SIZE);
        let other_str = other.to_limited_string(MAX_JSON_STRING_SIZE);

        self_str.cmp(&other_str)
    }

    /// Convert JsonValue to a size-limited string representation
    fn to_limited_string(&self, max_size: usize) -> String {
        let full_string = self.0.to_string();

        if full_string.len() <= max_size {
            full_string
        } else {
            // Truncate and add indicator
            let mut truncated = full_string.chars().take(max_size - 10).collect::<String>();
            truncated.push_str("...[TRUNC]");
            truncated
        }
    }
}

/// Iterator for traversing leaf values in a JSON structure
pub struct JsonLeafIterator<'a> {
    stack: Vec<&'a serde_json::Value>,
}

impl<'a> JsonLeafIterator<'a> {
    fn new(value: &'a serde_json::Value) -> Self {
        Self { stack: vec![value] }
    }
}

impl<'a> Iterator for JsonLeafIterator<'a> {
    type Item = &'a serde_json::Value;

    fn next(&mut self) -> Option<Self::Item> {
        use serde_json::Value;

        while let Some(current) = self.stack.pop() {
            match current {
                Value::Array(arr) => {
                    // Add array elements to stack in reverse order for correct iteration order
                    self.stack.extend(arr.iter().rev());
                }
                Value::Object(obj) => {
                    // Add object values to stack
                    self.stack.extend(obj.values().rev());
                }
                leaf => return Some(leaf),
            }
        }
        None
    }
}

/// Iterator for traversing key paths in a JSON structure
pub struct JsonPathIterator<'a> {
    stack: Vec<(&'a serde_json::Value, String)>,
}

impl<'a> JsonPathIterator<'a> {
    fn new(value: &'a serde_json::Value) -> Self {
        Self { stack: vec![(value, String::new())] }
    }
}

impl Iterator for JsonPathIterator<'_> {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        use serde_json::Value;

        while let Some((current, path)) = self.stack.pop() {
            match current {
                Value::Array(arr) => {
                    // Add array elements with indexed paths
                    for (i, item) in arr.iter().enumerate().rev() {
                        let new_path =
                            if path.is_empty() { format!("[{i}]") } else { format!("{path}[{i}]") };
                        self.stack.push((item, new_path));
                    }
                }
                Value::Object(obj) => {
                    // Add object values with key paths
                    for (key, value) in obj.iter().rev() {
                        let new_path =
                            if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                        self.stack.push((value, new_path));
                    }
                }
                _ => {
                    if !path.is_empty() {
                        return Some(path);
                    }
                }
            }
        }
        None
    }
}

/// A vector ordered by dimension and then by its elements as [`OrderedFloat`]s.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HashableVectorData(pub VectorData);

impl HashableVectorData {
    fn elements(&self) -> impl Iterator<Item = OrderedFloat> + '_ {
        self.0.data.iter().map(|&value| OrderedFloat(value.into()))
    }
}

impl PartialEq for HashableVectorData {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for HashableVectorData {}

impl std::hash::Hash for HashableVectorData {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.dimension.hash(state);
        self.elements().for_each(|value| value.hash(state));
    }
}

impl PartialOrd for HashableVectorData {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HashableVectorData {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.dimension.cmp(&other.0.dimension).then_with(|| self.elements().cmp(other.elements()))
    }
}

// Optional: Helper methods for DataType if needed, e.g., for type checking
impl DataType {
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Integer(_) => "Integer",
            Self::String(_) => "String",
            Self::Boolean(_) => "Boolean",
            Self::Float(_) => "Float",
            Self::Null => "Null",
            Self::Map(_) => "Map",
            Self::JsonBlob(_) => "JsonBlob",
            Self::RawBytes(_) => "RawBytes",
            Self::Vector(_) => "Vector",
            Self::Decimal(_) => "Decimal",
            Self::Date(_) => "Date",
            Self::Time(_) => "Time",
            Self::Timestamp(_) => "Timestamp",
            Self::TimestampTz(_) => "TimestampTz",
            Self::Interval(_) => "Interval",
            Self::Uuid(_) => "Uuid",
        }
    }
}

mod f32_vec_serde {
    use serde::de::{SeqAccess, Visitor};
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(data: &[f32], serializer: S) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() {
            return data.serialize(serializer);
        }
        let mut seq = serializer.serialize_seq(Some(data.len()))?;
        for &v in data {
            if v.is_finite() {
                seq.serialize_element(&v)?;
            } else if v.is_nan() {
                seq.serialize_element("NaN")?;
            } else if v.is_sign_positive() {
                seq.serialize_element("Infinity")?;
            } else {
                seq.serialize_element("-Infinity")?;
            }
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<f32>, D::Error> {
        if !deserializer.is_human_readable() {
            return Vec::<f32>::deserialize(deserializer);
        }

        struct F32Elem(f32);

        impl<'de> Deserialize<'de> for F32Elem {
            fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                struct ElemVisitor;
                impl Visitor<'_> for ElemVisitor {
                    type Value = F32Elem;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a finite f32 or \"NaN\"/\"Infinity\"/\"-Infinity\"")
                    }

                    fn visit_f32<E: serde::de::Error>(self, v: f32) -> Result<Self::Value, E> {
                        Ok(F32Elem(v))
                    }

                    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                        Ok(F32Elem(v as f32))
                    }

                    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                        Ok(F32Elem(v as f32))
                    }

                    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                        Ok(F32Elem(v as f32))
                    }

                    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        match v {
                            "NaN" => Ok(F32Elem(f32::NAN)),
                            "Infinity" => Ok(F32Elem(f32::INFINITY)),
                            "-Infinity" => Ok(F32Elem(f32::NEG_INFINITY)),
                            other => {
                                Err(E::invalid_value(serde::de::Unexpected::Str(other), &self))
                            }
                        }
                    }
                }
                d.deserialize_any(ElemVisitor)
            }
        }

        struct VecVisitor;
        impl<'de> Visitor<'de> for VecVisitor {
            type Value = Vec<f32>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence of f32 values")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
                while let Some(elem) = seq.next_element::<F32Elem>()? {
                    out.push(elem.0);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_seq(VecVisitor)
    }
}

/// Represents vector data, including its dimension and the actual vector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorData {
    pub dimension: u32,
    #[serde(with = "f32_vec_serde")]
    pub data: Vec<f32>,
}

impl VectorData {
    /// Creates a new `VectorData`, ensuring the data matches the dimension.
    /// Returns None if the data length does not match the dimension.
    #[must_use]
    pub fn new(dimension: u32, data: Vec<f32>) -> Option<Self> {
        if data.len() as u32 == dimension {
            // This covers both (0, empty_vec) and (N, vec_of_N_elements)
            // Note: A dimension of 0 might be valid for an "empty" vector concept.
            Some(Self { dimension, data })
        } else {
            None
        }
    }

    /// Calculates the Euclidean distance between this vector and another.
    /// Returns None if dimensions do not match or if dimension is 0.
    #[must_use]
    pub fn euclidean_distance(&self, other: &Self) -> Option<f32> {
        if self.dimension != other.dimension || self.dimension == 0 {
            return None;
        }
        crate::core::vector::similarity::euclidean_distance(&self.data, &other.data).ok()
    }

    /// Calculates the magnitude (L2 norm) of the vector
    #[must_use]
    pub fn magnitude(&self) -> f64 {
        self.data.iter().map(|&x| f64::from(x) * f64::from(x)).sum::<f64>().sqrt()
    }

    /// Calculates the L2 norm of the vector (alias for magnitude)
    #[must_use]
    pub fn norm(&self) -> f64 {
        self.magnitude()
    }
}

#[cfg(test)]
mod json_value_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_basic_json_comparison() {
        let json1 = JsonValue(json!({"a": 1, "b": [1, 2, 3]}));
        let json2 = JsonValue(json!({"a": 1, "b": [1, 2, 3]}));
        let json3 = JsonValue(json!({"a": 2, "b": [1, 2, 3]}));

        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
        assert_eq!(json1.cmp(&json3), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_array_comparison_with_iterators() {
        let json1 = JsonValue(json!([1, 2, 3, 4, 5]));
        let json2 = JsonValue(json!([1, 2, 3, 4, 5]));
        let json3 = JsonValue(json!([1, 2, 3, 4, 6]));
        let json4 = JsonValue(json!([1, 2, 3, 4]));

        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
        assert_eq!(json1.cmp(&json3), std::cmp::Ordering::Less);
        assert_eq!(json1.cmp(&json4), std::cmp::Ordering::Greater);
    }

    #[test]
    fn test_object_comparison_with_iterators() {
        let json1 = JsonValue(json!({"z": 1, "a": 2, "m": 3}));
        let json2 = JsonValue(json!({"a": 2, "m": 3, "z": 1}));
        let json3 = JsonValue(json!({"z": 1, "a": 3, "m": 3}));

        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
        assert_eq!(json1.cmp(&json3), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_nested_json_comparison() {
        let json1 = JsonValue(json!({
            "users": [
                {"name": "Alice", "age": 30, "hobbies": ["reading", "swimming"]},
                {"name": "Bob", "age": 25, "hobbies": ["gaming", "cooking"]}
            ],
            "meta": {"version": 1, "created": "2023-01-01"}
        }));

        let json2 = JsonValue(json!({
            "meta": {"created": "2023-01-01", "version": 1},
            "users": [
                {"hobbies": ["reading", "swimming"], "name": "Alice", "age": 30},
                {"age": 25, "name": "Bob", "hobbies": ["gaming", "cooking"]}
            ]
        }));

        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_recursion_depth_limit() {
        // Create a deeply nested JSON structure (smaller depth for testing)
        let mut deep_json = json!({"level": 0});
        for i in 1..=500 {
            deep_json = json!({"level": i, "nested": deep_json});
        }

        let json1 = JsonValue(deep_json.clone());
        let json2 = JsonValue(deep_json);

        // This should not cause a stack overflow
        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_custom_depth_limit() {
        let json1 = JsonValue(json!({"a": {"b": {"c": {"d": 1}}}}));
        let json2 = JsonValue(json!({"a": {"b": {"c": {"d": 2}}}}));

        // With a low depth limit, should fall back to string comparison
        let result = json1.cmp_with_custom_depth(&json2, 2);
        // String comparison of JSON representations
        assert_ne!(result, std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_nesting_depth_calculation() {
        let shallow = JsonValue(json!({"a": 1, "b": 2}));
        let deep = JsonValue(json!({"a": {"b": {"c": {"d": [1, 2, 3]}}}}));

        assert_eq!(shallow.nesting_depth(), 2); // {"a": 1} -> depth 2 (object + leaf)
        assert_eq!(deep.nesting_depth(), 6); // {"a": {"b": {"c": {"d": [1, 2, 3]}}}} = 6 levels
    }

    #[test]
    fn test_depth_threshold_check() {
        let json = JsonValue(json!({"a": {"b": {"c": {"d": 1}}}}));

        assert!(!json.exceeds_depth(5));
        assert!(json.exceeds_depth(3));
        assert!(json.exceeds_depth(2));
    }

    #[test]
    fn test_leaf_values_iterator() {
        let json = JsonValue(json!({
            "name": "Alice",
            "age": 30,
            "hobbies": ["reading", "swimming"],
            "address": {
                "street": "123 Main St",
                "city": "Anytown"
            }
        }));

        let leaves: Vec<_> = json.leaf_values().collect();

        // Should contain all leaf values (strings and numbers)
        assert_eq!(leaves.len(), 6); // "Alice", 30, "reading", "swimming", "123 Main St", "Anytown"

        // Check that we have the expected leaf values (order may vary)
        let leaf_strings: Vec<String> =
            leaves.iter().map(|v| v.to_string().trim_matches('"').to_string()).collect();

        assert!(leaf_strings.contains(&"Alice".to_string()));
        assert!(leaf_strings.contains(&"30".to_string()));
        assert!(leaf_strings.contains(&"reading".to_string()));
        assert!(leaf_strings.contains(&"swimming".to_string()));
        assert!(leaf_strings.contains(&"123 Main St".to_string()));
        assert!(leaf_strings.contains(&"Anytown".to_string()));
    }

    #[test]
    fn test_key_paths_iterator() {
        let json = JsonValue(json!({
            "user": {
                "name": "Alice",
                "contacts": {
                    "email": "alice@example.com"
                }
            },
            "items": ["item1", "item2"]
        }));

        let paths: Vec<_> = json.key_paths().collect();

        // Should contain paths to all leaf values
        assert!(paths.contains(&"user.name".to_string()));
        assert!(paths.contains(&"user.contacts.email".to_string()));
        assert!(paths.contains(&"items[0]".to_string()));
        assert!(paths.contains(&"items[1]".to_string()));
    }

    #[test]
    fn test_empty_structures() {
        let empty_array = JsonValue(json!([]));
        let empty_object = JsonValue(json!({}));
        let non_empty_array = JsonValue(json!([1]));
        let non_empty_object = JsonValue(json!({"a": 1}));

        assert_eq!(empty_array.cmp(&empty_array), std::cmp::Ordering::Equal);
        assert_eq!(empty_object.cmp(&empty_object), std::cmp::Ordering::Equal);
        assert_eq!(empty_array.cmp(&non_empty_array), std::cmp::Ordering::Less);
        assert_eq!(empty_object.cmp(&non_empty_object), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_type_ordering() {
        let null_val = JsonValue(json!(null));
        let bool_val = JsonValue(json!(true));
        let num_val = JsonValue(json!(42));
        let str_val = JsonValue(json!("hello"));
        let arr_val = JsonValue(json!([1, 2, 3]));
        let obj_val = JsonValue(json!({"key": "value"}));

        // Test the type ordering: null < bool < number < string < array < object
        assert_eq!(null_val.cmp(&bool_val), std::cmp::Ordering::Less);
        assert_eq!(bool_val.cmp(&num_val), std::cmp::Ordering::Less);
        assert_eq!(num_val.cmp(&str_val), std::cmp::Ordering::Less);
        assert_eq!(str_val.cmp(&arr_val), std::cmp::Ordering::Less);
        assert_eq!(arr_val.cmp(&obj_val), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_large_json_performance() {
        // Create a large JSON structure with many elements
        let mut large_object = serde_json::Map::new();
        for i in 0..1000 {
            large_object.insert(
                format!("key_{}", i),
                json!({
                    "id": i,
                    "data": vec![i; 10],
                    "nested": {
                        "value": i * 2,
                        "description": format!("Item {}", i)
                    }
                }),
            );
        }

        let json1 = JsonValue(serde_json::Value::Object(large_object.clone()));
        let json2 = JsonValue(serde_json::Value::Object(large_object));

        // This should complete efficiently without stack overflow
        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_iterator_early_termination() {
        // Test that comparison terminates early when differences are found
        let json1 = JsonValue(json!([1, 2, 3, 999999]));
        let json2 = JsonValue(json!([1, 2, 4, 0]));

        // Should terminate at the third element without comparing the fourth
        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Less);
    }

    #[test]
    fn test_mixed_nested_structures() {
        let json1 = JsonValue(json!({
            "arrays": [
                [1, 2, 3],
                [4, 5, 6]
            ],
            "objects": [
                {"a": 1, "b": 2},
                {"c": 3, "d": 4}
            ],
            "mixed": [
                {"array": [1, 2]},
                [{"object": "value"}]
            ]
        }));

        let json2 = JsonValue(json!({
            "mixed": [
                {"array": [1, 2]},
                [{"object": "value"}]
            ],
            "arrays": [
                [1, 2, 3],
                [4, 5, 6]
            ],
            "objects": [
                {"b": 2, "a": 1},
                {"d": 4, "c": 3}
            ]
        }));

        assert_eq!(json1.cmp(&json2), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_hash_based_fallback_comparison() {
        // Test the hash-based comparison fallback for deeply nested structures
        let json1 = JsonValue(json!({"a": {"b": {"c": {"d": 1}}}}));
        let json2 = JsonValue(json!({"a": {"b": {"c": {"d": 1}}}}));
        let json3 = JsonValue(json!({"a": {"b": {"c": {"d": 2}}}}));

        // Test with very low depth limit to trigger hash-based fallback
        assert_eq!(json1.cmp_with_custom_depth(&json2, 1), std::cmp::Ordering::Equal);
        assert_ne!(json1.cmp_with_custom_depth(&json3, 1), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_size_limited_string_comparison() {
        // Create large JSON structures that would exceed string size limit
        let large_array: Vec<i32> = (0..1000).collect();
        let json1 = JsonValue(json!({"data": large_array.clone()}));
        let json2 = JsonValue(json!({"data": large_array}));
        let json3 = JsonValue(json!({"data": (0..999).collect::<Vec<i32>>()}));

        // These should still compare correctly even with size limits
        assert_eq!(json1.cmp_with_custom_depth(&json2, 0), std::cmp::Ordering::Equal);
        assert_ne!(json1.cmp_with_custom_depth(&json3, 0), std::cmp::Ordering::Equal);
    }
}

#[cfg(test)]
mod json_value_benchmarks {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    /// Benchmark helper to create deeply nested JSON structures
    fn create_deep_json(depth: usize) -> serde_json::Value {
        let mut json = json!({"value": depth});
        for i in (0..depth).rev() {
            json = json!({"level": i, "nested": json});
        }
        json
    }

    /// Benchmark helper to create wide JSON structures
    fn create_wide_json(width: usize) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        for i in 0..width {
            object.insert(
                format!("key_{}", i),
                json!({
                    "id": i,
                    "data": vec![i; 5],
                    "metadata": {
                        "created": format!("2023-{:02}-{:02}", (i % 12) + 1, (i % 28) + 1),
                        "updated": format!("2024-{:02}-{:02}", (i % 12) + 1, (i % 28) + 1)
                    }
                }),
            );
        }
        serde_json::Value::Object(object)
    }

    #[test]
    #[ignore] // Ignore by default to avoid slow tests in CI
    fn benchmark_deep_json_comparison() {
        println!("\n=== Deep JSON Comparison Benchmark ===");

        for depth in [100, 500, 1000, 1500] {
            let json_data = create_deep_json(depth);
            let json1 = JsonValue(json_data.clone());
            let json2 = JsonValue(json_data);

            let start = Instant::now();
            let result = json1.cmp(&json2);
            let duration = start.elapsed();

            println!("Depth {}: {:?} in {:?}", depth, result, duration);
            assert_eq!(result, std::cmp::Ordering::Equal);
        }
    }

    #[test]
    #[ignore] // Ignore by default to avoid slow tests in CI
    fn benchmark_wide_json_comparison() {
        println!("\n=== Wide JSON Comparison Benchmark ===");

        for width in [100, 500, 1000, 2000] {
            let json_data = create_wide_json(width);
            let json1 = JsonValue(json_data.clone());
            let json2 = JsonValue(json_data);

            let start = Instant::now();
            let result = json1.cmp(&json2);
            let duration = start.elapsed();

            println!("Width {}: {:?} in {:?}", width, result, duration);
            assert_eq!(result, std::cmp::Ordering::Equal);
        }
    }

    #[test]
    #[ignore] // Ignore by default to avoid slow tests in CI
    fn benchmark_iterator_methods() {
        println!("\n=== Iterator Methods Benchmark ===");

        let complex_json = JsonValue(json!({
            "users": (0..100).map(|i| json!({
                "id": i,
                "name": format!("User {}", i),
                "profile": {
                    "age": 20 + (i % 50),
                    "interests": ["reading", "gaming", "cooking"],
                    "settings": {
                        "theme": "dark",
                        "notifications": true,
                        "privacy": {
                            "public": i % 2 == 0,
                            "searchable": true
                        }
                    }
                }
            })).collect::<Vec<_>>(),
            "metadata": {
                "version": "1.0",
                "created": "2023-01-01",
                "features": ["auth", "profiles", "notifications"]
            }
        }));

        // Benchmark nesting depth calculation
        let start = Instant::now();
        let depth = complex_json.nesting_depth();
        let depth_duration = start.elapsed();
        println!("Nesting depth calculation: {} in {:?}", depth, depth_duration);

        // Benchmark depth threshold check
        let start = Instant::now();
        let exceeds = complex_json.exceeds_depth(10);
        let threshold_duration = start.elapsed();
        println!("Depth threshold check: {} in {:?}", exceeds, threshold_duration);

        // Benchmark leaf values iteration
        let start = Instant::now();
        let leaf_count = complex_json.leaf_values().count();
        let leaf_duration = start.elapsed();
        println!("Leaf values iteration: {} leaves in {:?}", leaf_count, leaf_duration);

        // Benchmark key paths iteration
        let start = Instant::now();
        let path_count = complex_json.key_paths().count();
        let path_duration = start.elapsed();
        println!("Key paths iteration: {} paths in {:?}", path_count, path_duration);
    }

    #[test]
    #[ignore] // Ignore by default to avoid slow tests in CI
    fn benchmark_comparison_early_termination() {
        println!("\n=== Early Termination Benchmark ===");

        // Create two large arrays that differ only in the first element
        let arr1: Vec<_> = (0..10000).collect();
        let arr2: Vec<_> = std::iter::once(1).chain(1..10000).collect();

        let json1 = JsonValue(json!(arr1));
        let json2 = JsonValue(json!(arr2));

        let start = Instant::now();
        let result = json1.cmp(&json2);
        let duration = start.elapsed();

        println!("Large array early termination: {:?} in {:?}", result, duration);
        assert_eq!(result, std::cmp::Ordering::Less);

        // Should be very fast due to early termination
        assert!(duration.as_millis() < 10, "Early termination should be very fast");
    }

    #[test]
    fn demonstrate_iterator_patterns() {
        println!("\n=== Iterator Patterns Demonstration ===");

        let json = JsonValue(json!({
            "analytics": {
                "users": [
                    {"id": 1, "sessions": [{"duration": 300}, {"duration": 450}]},
                    {"id": 2, "sessions": [{"duration": 200}, {"duration": 600}]}
                ],
                "metrics": {
                    "daily": [100, 150, 200],
                    "weekly": [700, 1050, 1400]
                }
            }
        }));

        // Demonstrate leaf values iterator
        println!("Leaf values:");
        json.leaf_values().take(5).for_each(|leaf| println!("  {}", leaf));

        // Demonstrate key paths iterator
        println!("Key paths:");
        json.key_paths().take(8).for_each(|path| println!("  {}", path));

        // Demonstrate iterator combinators for analysis
        let numeric_leaves: Vec<_> =
            json.leaf_values().filter(|v| v.is_number()).filter_map(|v| v.as_f64()).collect();

        println!("Numeric values: {:?}", numeric_leaves);

        // Use iterator combinators for statistics
        let sum: f64 = numeric_leaves.iter().sum();
        let count = numeric_leaves.len();
        let average = if count > 0 { sum / count as f64 } else { 0.0 };

        println!("Statistics - Sum: {}, Count: {}, Average: {:.2}", sum, count, average);
    }

    #[test]
    fn demonstrate_iterator_usage() {
        println!("\n=== Iterator Usage Examples ===");

        let json = JsonValue(json!({
            "products": [
                {"name": "Laptop", "price": 999.99, "category": "Electronics"},
                {"name": "Book", "price": 29.99, "category": "Education"},
                {"name": "Headphones", "price": 199.99, "category": "Electronics"}
            ]
        }));

        // Use windows iterator pattern for comparing adjacent elements
        let prices: Vec<f64> = json.leaf_values().filter_map(|v| v.as_f64()).collect();

        if prices.len() >= 2 {
            let price_differences: Vec<f64> =
                prices.windows(2).map(|window| (window[1] - window[0]).abs()).collect();

            println!("Price differences: {:?}", price_differences);
        }

        // Use iterator combinators for grouping and analysis
        let paths: Vec<String> = json.key_paths().collect();
        let category_paths: Vec<_> =
            paths.iter().filter(|path| path.contains("category")).collect();

        println!("Category paths: {:?}", category_paths);

        // Demonstrate chunking patterns
        let all_leaves: Vec<_> = json.leaf_values().collect();
        let chunked: Vec<_> = all_leaves.chunks(3).map(|chunk| chunk.len()).collect();

        println!("Chunk sizes: {:?}", chunked);
    }
}

#[cfg(test)]
mod ordered_float_tests {
    use super::OrderedFloat;
    use std::cmp::Ordering;
    use std::collections::HashSet;

    #[test]
    fn order_equality_and_hash_agree() {
        // Two NaN bit patterns and both zeros. Equal values share a rank.
        let ranked = [
            (f64::NEG_INFINITY, 0),
            (-1.0, 1),
            (-0.0, 2),
            (0.0, 2),
            (f64::MIN_POSITIVE, 3),
            (f64::INFINITY, 4),
            (f64::NAN, 5),
            (-f64::from_bits(f64::NAN.to_bits() | 1), 5),
        ];
        for (a, rank_a) in ranked {
            for (b, rank_b) in ranked {
                let (x, y) = (OrderedFloat(a), OrderedFloat(b));
                assert_eq!(x.cmp(&y), rank_a.cmp(&rank_b), "{a:?} and {b:?}");
                assert_eq!(x.partial_cmp(&y), Some(x.cmp(&y)));
                assert_eq!(x == y, x.cmp(&y) == Ordering::Equal);
                let distinct = HashSet::from([x, y]).len();
                assert_eq!(distinct, if rank_a == rank_b { 1 } else { 2 }, "{a:?} and {b:?}");
            }
        }
    }

    #[test]
    fn vectors_follow_the_order_of_their_elements() {
        let vector = |data: &[f32]| {
            super::HashableVectorData(super::VectorData {
                dimension: data.len() as u32,
                data: data.to_vec(),
            })
        };
        let ascending = [
            vector(&[9.0]),
            vector(&[0.0, 1.0]),
            vector(&[0.0, f32::NAN]),
            vector(&[1.0, 0.0]),
            vector(&[f32::NAN, 0.0]),
        ];
        for (i, a) in ascending.iter().enumerate() {
            for (j, b) in ascending.iter().enumerate() {
                assert_eq!(a.cmp(b), i.cmp(&j), "{a:?} and {b:?}");
                assert_eq!(a == b, i == j);
            }
        }
        assert_eq!(HashSet::from([vector(&[0.0]), vector(&[-0.0])]).len(), 1);
    }

    #[test]
    fn a_nan_does_not_disturb_a_sort() {
        let mut values = [3.0, f64::NAN, 1.0, f64::NAN, 2.0].map(OrderedFloat);
        values.sort();
        assert_eq!(values, [1.0, 2.0, 3.0, f64::NAN, f64::NAN].map(OrderedFloat));
    }

    #[test]
    fn ordered_float_serde_supports_human_readable_and_binary_formats() {
        use serde::de::{self, Deserialize, Deserializer, Visitor};
        use serde::ser::{self, Serialize, Serializer};

        // Human-readable JSON round-trip (finite as numbers, non-finite as canonical strings).
        for value in [0.0, -0.0, 1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let encoded = serde_json::to_string(&OrderedFloat(value)).unwrap();
            let decoded: OrderedFloat = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, OrderedFloat(value));
            if value.is_finite() {
                assert!(!encoded.starts_with('"'), "finite float must stay JSON number: {encoded}");
            }
        }
        assert_eq!(serde_json::from_str::<OrderedFloat>("42").unwrap(), OrderedFloat(42.0));
        assert_eq!(serde_json::from_str::<OrderedFloat>("-7").unwrap(), OrderedFloat(-7.0));

        // Minimal non-human-readable binary serializer/deserializer that rejects
        // `serialize_str` and `deserialize_any`, matching bincode/postcard constraints.
        struct RawF64Ser;
        #[derive(Debug)]
        struct RawErr(String);
        impl std::fmt::Display for RawErr {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl std::error::Error for RawErr {}
        impl ser::Error for RawErr {
            fn custom<T: std::fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }
        impl de::Error for RawErr {
            fn custom<T: std::fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }

        impl Serializer for RawF64Ser {
            type Ok = [u8; 8];
            type Error = RawErr;
            type SerializeSeq = ser::Impossible<[u8; 8], RawErr>;
            type SerializeTuple = ser::Impossible<[u8; 8], RawErr>;
            type SerializeTupleStruct = ser::Impossible<[u8; 8], RawErr>;
            type SerializeTupleVariant = ser::Impossible<[u8; 8], RawErr>;
            type SerializeMap = ser::Impossible<[u8; 8], RawErr>;
            type SerializeStruct = ser::Impossible<[u8; 8], RawErr>;
            type SerializeStructVariant = ser::Impossible<[u8; 8], RawErr>;

            fn is_human_readable(&self) -> bool {
                false
            }
            fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> {
                Ok(v.to_le_bytes())
            }
            fn serialize_bool(self, _: bool) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_i8(self, _: i8) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_i16(self, _: i16) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_i32(self, _: i32) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_i64(self, _: i64) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_u8(self, _: u8) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_u16(self, _: u16) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_u32(self, _: u32) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_u64(self, _: u64) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_f32(self, _: f32) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_char(self, _: char) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_str(self, _: &str) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("binary serializer forbids str".into()))
            }
            fn serialize_bytes(self, _: &[u8]) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_unit_struct(self, _: &'static str) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_unit_variant(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
            ) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_newtype_struct<T: ?Sized + Serialize>(
                self,
                _: &'static str,
                _: &T,
            ) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_newtype_variant<T: ?Sized + Serialize>(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
                _: &T,
            ) -> Result<Self::Ok, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_tuple_struct(
                self,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeTupleStruct, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_tuple_variant(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeTupleVariant, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_struct(
                self,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeStruct, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
            fn serialize_struct_variant(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeStructVariant, Self::Error> {
                Err(RawErr("unexpected".into()))
            }
        }

        struct RawF64De([u8; 8]);
        impl<'de> Deserializer<'de> for RawF64De {
            type Error = RawErr;
            fn is_human_readable(&self) -> bool {
                false
            }
            fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                visitor.visit_f64(f64::from_le_bytes(self.0))
            }
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
                Err(RawErr("deserialize_any is not supported by binary format".into()))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }

        for value in [0.0, -0.0, 1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bytes = OrderedFloat(value).serialize(RawF64Ser).unwrap();
            let decoded = OrderedFloat::deserialize(RawF64De(bytes)).unwrap();
            assert_eq!(decoded, OrderedFloat(value));
            assert_eq!(decoded.0.is_nan(), value.is_nan());
        }
    }

    #[test]
    fn vector_data_serde_preserves_finite_json_and_roundtrips_nonfinite_f32() {
        let finite = super::VectorData::new(3, vec![1.0, -2.5, 0.0]).unwrap();
        let finite_json = serde_json::to_string(&finite).unwrap();
        assert_eq!(finite_json, r#"{"dimension":3,"data":[1.0,-2.5,0.0]}"#);
        assert_eq!(serde_json::from_str::<super::VectorData>(&finite_json).unwrap(), finite);

        let mixed =
            super::VectorData::new(5, vec![1.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.0])
                .unwrap();
        let encoded = serde_json::to_string(&mixed).unwrap();
        assert!(!encoded.contains("null"), "non-finite f32 must not serialize as null: {encoded}");
        let decoded: super::VectorData = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.dimension, 5);
        assert_eq!(decoded.data[0], 1.5);
        assert!(decoded.data[1].is_nan());
        assert!(decoded.data[2].is_infinite() && decoded.data[2].is_sign_positive());
        assert!(decoded.data[3].is_infinite() && decoded.data[3].is_sign_negative());
        assert_eq!(decoded.data[4], 0.0);
    }

    #[test]
    fn vector_data_binary_serde_nested_map_and_euclidean_distance() {
        use serde::de::{self, Deserializer, SeqAccess, Visitor};
        use serde::ser::{self, Serialize, SerializeSeq, Serializer};

        #[derive(Debug)]
        struct BinErr(String);
        impl std::fmt::Display for BinErr {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl std::error::Error for BinErr {}
        impl ser::Error for BinErr {
            fn custom<T: std::fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }
        impl de::Error for BinErr {
            fn custom<T: std::fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }

        // Strict non-human-readable f32-slice serializer rejecting `serialize_str`.
        struct BinF32SeqSer;
        struct BinF32SeqAcc(Vec<[u8; 4]>);
        impl SerializeSeq for BinF32SeqAcc {
            type Ok = Vec<[u8; 4]>;
            type Error = BinErr;
            fn serialize_element<T: ?Sized + Serialize>(
                &mut self,
                value: &T,
            ) -> Result<(), BinErr> {
                struct RawF32ElemSer;
                impl Serializer for RawF32ElemSer {
                    type Ok = [u8; 4];
                    type Error = BinErr;
                    type SerializeSeq = ser::Impossible<[u8; 4], BinErr>;
                    type SerializeTuple = ser::Impossible<[u8; 4], BinErr>;
                    type SerializeTupleStruct = ser::Impossible<[u8; 4], BinErr>;
                    type SerializeTupleVariant = ser::Impossible<[u8; 4], BinErr>;
                    type SerializeMap = ser::Impossible<[u8; 4], BinErr>;
                    type SerializeStruct = ser::Impossible<[u8; 4], BinErr>;
                    type SerializeStructVariant = ser::Impossible<[u8; 4], BinErr>;
                    fn is_human_readable(&self) -> bool {
                        false
                    }
                    fn serialize_f32(self, v: f32) -> Result<[u8; 4], BinErr> {
                        Ok(v.to_le_bytes())
                    }
                    fn serialize_str(self, _: &str) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("binary serializer forbids str".into()))
                    }
                    fn serialize_bool(self, _: bool) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_i8(self, _: i8) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_i16(self, _: i16) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_i32(self, _: i32) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_i64(self, _: i64) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_u8(self, _: u8) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_u16(self, _: u16) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_u32(self, _: u32) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_u64(self, _: u64) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_f64(self, _: f64) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_char(self, _: char) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_bytes(self, _: &[u8]) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_none(self) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_some<U: ?Sized + Serialize>(
                        self,
                        _: &U,
                    ) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_unit(self) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_unit_struct(self, _: &'static str) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_unit_variant(
                        self,
                        _: &'static str,
                        _: u32,
                        _: &'static str,
                    ) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_newtype_struct<U: ?Sized + Serialize>(
                        self,
                        _: &'static str,
                        _: &U,
                    ) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_newtype_variant<U: ?Sized + Serialize>(
                        self,
                        _: &'static str,
                        _: u32,
                        _: &'static str,
                        _: &U,
                    ) -> Result<[u8; 4], BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_tuple_struct(
                        self,
                        _: &'static str,
                        _: usize,
                    ) -> Result<Self::SerializeTupleStruct, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_tuple_variant(
                        self,
                        _: &'static str,
                        _: u32,
                        _: &'static str,
                        _: usize,
                    ) -> Result<Self::SerializeTupleVariant, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_struct(
                        self,
                        _: &'static str,
                        _: usize,
                    ) -> Result<Self::SerializeStruct, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                    fn serialize_struct_variant(
                        self,
                        _: &'static str,
                        _: u32,
                        _: &'static str,
                        _: usize,
                    ) -> Result<Self::SerializeStructVariant, BinErr> {
                        Err(BinErr("unexpected".into()))
                    }
                }
                self.0.push(value.serialize(RawF32ElemSer)?);
                Ok(())
            }
            fn end(self) -> Result<Vec<[u8; 4]>, BinErr> {
                Ok(self.0)
            }
        }
        impl Serializer for BinF32SeqSer {
            type Ok = Vec<[u8; 4]>;
            type Error = BinErr;
            type SerializeSeq = BinF32SeqAcc;
            type SerializeTuple = ser::Impossible<Vec<[u8; 4]>, BinErr>;
            type SerializeTupleStruct = ser::Impossible<Vec<[u8; 4]>, BinErr>;
            type SerializeTupleVariant = ser::Impossible<Vec<[u8; 4]>, BinErr>;
            type SerializeMap = ser::Impossible<Vec<[u8; 4]>, BinErr>;
            type SerializeStruct = ser::Impossible<Vec<[u8; 4]>, BinErr>;
            type SerializeStructVariant = ser::Impossible<Vec<[u8; 4]>, BinErr>;
            fn is_human_readable(&self) -> bool {
                false
            }
            fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, BinErr> {
                Ok(BinF32SeqAcc(Vec::with_capacity(len.unwrap_or(0))))
            }
            fn serialize_bool(self, _: bool) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_i8(self, _: i8) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_i16(self, _: i16) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_i32(self, _: i32) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_i64(self, _: i64) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_u8(self, _: u8) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_u16(self, _: u16) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_u32(self, _: u32) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_u64(self, _: u64) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_f32(self, _: f32) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_f64(self, _: f64) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_char(self, _: char) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_str(self, _: &str) -> Result<Self::Ok, BinErr> {
                Err(BinErr("binary serializer forbids str".into()))
            }
            fn serialize_bytes(self, _: &[u8]) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_none(self) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_unit(self) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_unit_struct(self, _: &'static str) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_unit_variant(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
            ) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_newtype_struct<T: ?Sized + Serialize>(
                self,
                _: &'static str,
                _: &T,
            ) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_newtype_variant<T: ?Sized + Serialize>(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
                _: &T,
            ) -> Result<Self::Ok, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_tuple_struct(
                self,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeTupleStruct, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_tuple_variant(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeTupleVariant, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_struct(
                self,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeStruct, BinErr> {
                Err(BinErr("unexpected".into()))
            }
            fn serialize_struct_variant(
                self,
                _: &'static str,
                _: u32,
                _: &'static str,
                _: usize,
            ) -> Result<Self::SerializeStructVariant, BinErr> {
                Err(BinErr("unexpected".into()))
            }
        }

        // Strict non-human-readable f32-slice deserializer rejecting `deserialize_any`.
        struct BinF32ElemDe([u8; 4]);
        impl<'de> Deserializer<'de> for BinF32ElemDe {
            type Error = BinErr;
            fn is_human_readable(&self) -> bool {
                false
            }
            fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BinErr> {
                visitor.visit_f32(f32::from_le_bytes(self.0))
            }
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, BinErr> {
                Err(BinErr("binary deserializer forbids deserialize_any".into()))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }
        struct BinF32SeqDe {
            items: std::vec::IntoIter<[u8; 4]>,
        }
        impl<'de> SeqAccess<'de> for BinF32SeqDe {
            type Error = BinErr;
            fn next_element_seed<T: de::DeserializeSeed<'de>>(
                &mut self,
                seed: T,
            ) -> Result<Option<T::Value>, BinErr> {
                match self.items.next() {
                    Some(bytes) => seed.deserialize(BinF32ElemDe(bytes)).map(Some),
                    None => Ok(None),
                }
            }
        }
        impl<'de> Deserializer<'de> for BinF32SeqDe {
            type Error = BinErr;
            fn is_human_readable(&self) -> bool {
                false
            }
            fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BinErr> {
                visitor.visit_seq(self)
            }
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, BinErr> {
                Err(BinErr("binary deserializer forbids deserialize_any".into()))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }

        let vals = vec![1.5_f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.0_f32];
        let raw_bytes = super::f32_vec_serde::serialize(&vals, BinF32SeqSer).unwrap();
        let decoded =
            super::f32_vec_serde::deserialize(BinF32SeqDe { items: raw_bytes.into_iter() })
                .unwrap();
        assert_eq!(decoded.len(), 5);
        assert_eq!(decoded[0], 1.5);
        assert!(decoded[1].is_nan());
        assert!(decoded[2].is_infinite() && decoded[2].is_sign_positive());
        assert!(decoded[3].is_infinite() && decoded[3].is_sign_negative());
        assert_eq!(decoded[4].to_bits(), (-0.0_f32).to_bits());

        // Nested DataType::Map containing non-finite Float and VectorData round-trips cleanly.
        let mut map = std::collections::HashMap::new();
        map.insert(b"f_nan".to_vec(), super::DataType::Float(OrderedFloat(f64::NAN)));
        map.insert(b"f_inf".to_vec(), super::DataType::Float(OrderedFloat(f64::INFINITY)));
        map.insert(b"f_ninf".to_vec(), super::DataType::Float(OrderedFloat(f64::NEG_INFINITY)));
        map.insert(
            b"vec".to_vec(),
            super::DataType::Vector(super::HashableVectorData(
                super::VectorData::new(3, vec![f32::NAN, f32::INFINITY, -1.25]).unwrap(),
            )),
        );
        let nested = super::DataType::Map(super::JsonSafeMap(map));
        let encoded_map = serde_json::to_vec(&nested).unwrap();
        let decoded_map: super::DataType = serde_json::from_slice(&encoded_map).unwrap();
        assert_eq!(decoded_map, nested);

        // VectorData::euclidean_distance uses SIMD + f64 fallback for extreme magnitudes.
        assert_eq!(
            super::VectorData::new(0, vec![])
                .unwrap()
                .euclidean_distance(&super::VectorData::new(0, vec![]).unwrap()),
            None
        );
        let big = super::VectorData::new(16, vec![1.0e20_f32; 16]).unwrap();
        let zero = super::VectorData::new(16, vec![0.0_f32; 16]).unwrap();
        let big_dist = big.euclidean_distance(&zero).unwrap();
        assert!(big_dist.is_finite() && (big_dist - 4.0e20_f32).abs() < 1e15);
        let tiny = super::VectorData::new(16, vec![1.0e-25_f32; 16]).unwrap();
        let tiny_dist = tiny.euclidean_distance(&zero).unwrap();
        assert!((tiny_dist - 4.0e-25_f32).abs() < 1e-30);
    }
}
