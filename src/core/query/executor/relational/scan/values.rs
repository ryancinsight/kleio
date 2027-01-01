//! Transaction-visible point lookups and owned fallback.
use super::{KeyValueStore, OxidbError, RowSource};
use std::borrow::Cow;

type RawKvRows = Vec<(Vec<u8>, Vec<u8>)>;

impl<'a, S: KeyValueStore<Vec<u8>, Vec<u8>>> RowSource<'a, S> {
    pub(crate) fn scan_visible_fallback(&self) -> Result<RawKvRows, OxidbError> {
        self.store.scan_visible(self.snapshot_id, self.committed)
    }

    pub(crate) fn load_visible_value(&self, key: &[u8]) -> Result<Option<Vec<u8>>, OxidbError> {
        self.visible_value(&key.to_vec()).map(|value| value.map(Cow::into_owned))
    }

    /// Decode while the caller's storage read guard is still held. Only a
    /// provider without borrowed lookup uses the existing owned fallback.
    pub(super) fn with_visible_value<T>(
        &self,
        key: &Vec<u8>,
        decode: impl FnOnce(&[u8]) -> Result<T, OxidbError>,
    ) -> Result<Option<T>, OxidbError> {
        self.visible_value(key)?.as_deref().map(decode).transpose()
    }

    fn visible_value(&self, key: &Vec<u8>) -> Result<Option<Cow<'_, [u8]>>, OxidbError> {
        borrow_or_owned(
            self.store.borrowed_visible_value(key, self.snapshot_id, self.committed),
            || self.store.get(key, self.snapshot_id, self.committed),
        )
    }
}

fn borrow_or_owned<'a>(
    borrowed: Result<Option<&'a Vec<u8>>, OxidbError>,
    owned: impl FnOnce() -> Result<Option<Vec<u8>>, OxidbError>,
) -> Result<Option<Cow<'a, [u8]>>, OxidbError> {
    match borrowed {
        Ok(value) => Ok(value.map(|bytes| Cow::Borrowed(bytes.as_slice()))),
        Err(OxidbError::NotImplemented { .. }) => owned().map(|value| value.map(Cow::Owned)),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_lookup_never_clones_or_retries_and_owned_fallback_is_explicit() {
        let value = vec![1, 2, 3];
        let borrowed =
            borrow_or_owned(Ok(Some(&value)), || panic!("owned fallback")).unwrap().unwrap();
        assert!(matches!(borrowed, Cow::Borrowed(_)));
        assert_eq!(borrowed.as_ptr(), value.as_ptr());
        assert!(borrow_or_owned(Ok(None), || panic!("owned fallback")).unwrap().is_none());
        let rejected = borrow_or_owned(Err(OxidbError::Storage("read failure".into())), || {
            panic!("owned fallback after read error")
        });
        assert!(matches!(rejected, Err(OxidbError::Storage(msg)) if msg == "read failure"));
        let bytes = vec![4, 5];
        let pointer = bytes.as_ptr();
        let fallback =
            borrow_or_owned(Err(OxidbError::NotImplemented { feature: "fixture".into() }), || {
                Ok(Some(bytes))
            })
            .unwrap()
            .unwrap();
        assert!(matches!(fallback, Cow::Owned(_)));
        let owned = fallback.into_owned();
        assert_eq!(owned.as_ptr(), pointer); // no second owned copy
        assert_eq!(owned, [4, 5]);
        assert!(borrow_or_owned(
            Err(OxidbError::NotImplemented { feature: "fixture".into() }),
            || Ok(None)
        )
        .unwrap()
        .is_none());
    }
}
