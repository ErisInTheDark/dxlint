//! Serde for the shapes compiled configs hold that serde's derives don't
//! cover, for `#[serde(with = ...)]`: a compiled config is saved between
//! runs and loaded instead of built again.

/// `[T; N]` of any length, as a sequence (serde's own stop at 32).
pub mod array {
    use serde::de::{Deserialize, Deserializer, Error};
    use serde::ser::{Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize, const N: usize>(value: &[T; N], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(d: D) -> Result<[T; N], D::Error> {
        let items: Vec<T> = Vec::deserialize(d)?;
        let len = items.len();
        items.try_into().map_err(|_| D::Error::invalid_length(len, &"the array's length"))
    }
}

/// `Box<[T; N]>` of any length.
pub mod boxed_array {
    use serde::de::{Deserialize, Deserializer, Error};
    use serde::ser::{Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize, const N: usize>(value: &[T; N], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(value.iter())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(d: D) -> Result<Box<[T; N]>, D::Error> {
        let items: Vec<T> = Vec::deserialize(d)?;
        let len = items.len();
        items.into_boxed_slice().try_into().map_err(|_| D::Error::invalid_length(len, &"the array's length"))
    }
}

/// An `Arc` many owners share, written once while [`shared::writing`] and
/// read back as one `Arc` while [`shared::reading`]: a loaded value shares
/// what the saved one did, instead of a copy per owner.
pub mod shared {
    use std::any::Any;
    use std::cell::RefCell;
    use std::marker::PhantomData;
    use std::sync::Arc;

    use serde::de::{Deserialize, Deserializer, EnumAccess, Error, VariantAccess, Visitor};
    use serde::ser::{Serialize, Serializer};

    type Read = Vec<Option<Arc<dyn Any + Send + Sync>>>;

    thread_local! {
        /// Each value written so far, by address: its number.
        static WRITTEN: RefCell<Option<crate::fx_hash::FxHashMap<usize, u32>>> = const { RefCell::new(None) };
        /// Each value read so far, by number (`None` while its own parts are).
        static READ: RefCell<Option<Read>> = const { RefCell::new(None) };
    }

    /// Runs `write` with shared values numbered: each written once.
    pub fn writing<R>(write: impl FnOnce() -> R) -> R {
        let before = WRITTEN.replace(Some(Default::default()));
        let written = write();
        WRITTEN.set(before);
        written
    }

    /// Runs `read` with shared values numbered as [`writing`] numbered them.
    pub fn reading<R>(read: impl FnOnce() -> R) -> R {
        let before = READ.replace(Some(Vec::new()));
        let done = read();
        READ.set(before);
        done
    }

    pub fn serialize<S: Serializer, T: Serialize>(value: &Arc<T>, s: S) -> Result<S::Ok, S::Error> {
        let address = Arc::as_ptr(value) as usize;
        let seen = WRITTEN.with_borrow_mut(|written| {
            let written = written.as_mut()?;
            let next = written.len() as u32;
            match written.get(&address) {
                Some(&id) => Some(id),
                None => { written.insert(address, next); None }
            }
        });
        match seen {
            Some(id) => s.serialize_newtype_variant("Shared", 1, "Seen", &id),
            None => s.serialize_newtype_variant("Shared", 0, "New", &**value),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de> + Send + Sync + 'static>(d: D) -> Result<Arc<T>, D::Error> {
        struct Shared<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de> + Send + Sync + 'static> Visitor<'de> for Shared<T> {
            type Value = Arc<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a shared value")
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Arc<T>, A::Error> {
                let (tag, variant) = data.variant::<u32>()?;
                match tag {
                    0 => {
                        let slot = READ.with_borrow_mut(|read| read.as_mut().map(|read| { read.push(None); read.len() - 1 }));
                        let value = Arc::new(variant.newtype_variant::<T>()?);
                        if let Some(slot) = slot {
                            READ.with_borrow_mut(|read| if let Some(read) = read { read[slot] = Some(value.clone()) });
                        }
                        Ok(value)
                    }
                    1 => {
                        let id = variant.newtype_variant::<u32>()? as usize;
                        let found = READ.with_borrow(|read| read.as_ref().and_then(|read| read.get(id).cloned().flatten()));
                        found.and_then(|value| value.downcast::<T>().ok()).ok_or_else(|| A::Error::custom("a shared value read before it was written"))
                    }
                    _ => Err(A::Error::custom("not a shared value")),
                }
            }
        }
        d.deserialize_enum("Shared", &["New", "Seen"], Shared(PhantomData))
    }
}

/// `Vec<Arc<T>>` of [`shared`] values.
pub mod shared_list {
    use std::sync::Arc;

    use serde::de::{Deserialize, Deserializer};
    use serde::ser::{Serialize, Serializer};

    struct Item<'a, T>(&'a Arc<T>);

    impl<T: Serialize> Serialize for Item<'_, T> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            super::shared::serialize(self.0, s)
        }
    }

    struct Owned<T>(Arc<T>);

    impl<'de, T: Deserialize<'de> + Send + Sync + 'static> Deserialize<'de> for Owned<T> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            super::shared::deserialize(d).map(Owned)
        }
    }

    pub fn serialize<S: Serializer, T: Serialize>(items: &[Arc<T>], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(items.iter().map(Item))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de> + Send + Sync + 'static>(d: D) -> Result<Vec<Arc<T>>, D::Error> {
        Ok(Vec::<Owned<T>>::deserialize(d)?.into_iter().map(|item| item.0).collect())
    }
}

/// `OnceLock<T>` as the value it holds, if any.
pub mod once_lock {
    use std::sync::OnceLock;

    use serde::de::{Deserialize, Deserializer};
    use serde::ser::{Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize>(value: &OnceLock<T>, s: S) -> Result<S::Ok, S::Error> {
        value.get().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<OnceLock<T>, D::Error> {
        Ok(Option::<T>::deserialize(d)?.map_or_else(OnceLock::new, OnceLock::from))
    }
}
