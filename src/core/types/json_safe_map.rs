//! Shared on-disk JSON map codec and borrowed row serialization.
use super::{DataType, JsonSafeMap};
use serde::Serialize;
use serde_with::{base64::Base64, base64::Standard, formats::Padded, ser::SerializeAsWrap, Same};
use std::collections::HashMap;

// Keep the owning and borrowed variants on the exact same Serde map codec.
pub(super) type MapCodec = HashMap<Base64<Standard, Padded>, Same>;
type Fields = HashMap<Vec<u8>, DataType>;

impl std::hash::Hash for JsonSafeMap {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Hash the length of the map
        self.0.len().hash(state);
        // Sort keys for consistent hashing
        let mut sorted_keys: Vec<_> = self.0.keys().collect();
        sorted_keys.sort();
        for key in sorted_keys {
            key.hash(state);
            self.0[key].hash(state);
        }
    }
}

impl PartialOrd for JsonSafeMap {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsonSafeMap {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Compare by length first
        match self.0.len().cmp(&other.0.len()) {
            std::cmp::Ordering::Equal => {
                // If same length, compare sorted key-value pairs
                let mut self_pairs: Vec<_> = self.0.iter().collect();
                let mut other_pairs: Vec<_> = other.0.iter().collect();
                self_pairs.sort_by_key(|(k, _)| *k);
                other_pairs.sort_by_key(|(k, _)| *k);
                self_pairs.cmp(&other_pairs)
            }
            other => other,
        }
    }
}

// JSON-only borrowed view of DataType::Map's existing externally tagged wire
// form. The codec borrows every key/value; no intermediate row map is cloned.
#[derive(Serialize)]
#[serde(rename = "DataType")]
enum JsonMapView<'a> {
    Map(SerializeAsWrap<'a, Fields, MapCodec>),
}

pub(crate) fn serialize_json_map(map: &Fields) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&JsonMapView::Map(SerializeAsWrap::new(map)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_map_is_byte_identical_to_owned_external_tag_and_base64_keys() {
        let binary = HashMap::from([(vec![255], DataType::Integer(2))]);
        assert_eq!(serialize_json_map(&binary).unwrap(), br#"{"Map":{"/w==":{"Integer":2}}}"#);
        let nested = HashMap::from([
            (vec![0, 255], DataType::Map(JsonSafeMap(binary))),
            (b"text".to_vec(), DataType::String("line\n雪".into())),
            (b"null".to_vec(), DataType::Null),
            (b"raw".to_vec(), DataType::RawBytes(vec![0, 128, 255])),
        ]);
        for map in [&HashMap::new(), &nested] {
            let owned = serde_json::to_vec(&DataType::Map(JsonSafeMap(map.clone()))).unwrap();
            let borrowed = serialize_json_map(map).unwrap();
            assert_eq!(borrowed, owned);
            assert_eq!(
                serde_json::from_slice::<DataType>(&borrowed).unwrap(),
                DataType::Map(JsonSafeMap(map.clone()))
            );
        }
    }
}
