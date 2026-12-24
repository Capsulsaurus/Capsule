//! The keys a build does not know inside a value it does.
//!
//! [Metadata — Schema] keeps them at every depth: a value is decoded into its known fields and an
//! [`Unknown`] holding the rest, and is encoded from both. `open_record!` writes
//! that decoder. The keys have no meaning here, so they are never acted on. They are kept
//! when a value is written back, carried over when one value takes another's place
//! ([`OpenValue::carry`]), and dropped when a copy crosses a trust boundary
//! ([`OpenValue::forget_unknown`]).
//!
//! [Metadata — Schema]: https://docs/design/metadata/#sidecar-schema-v1

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use ciborium::value::Value;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserializer, Serialize};
use uuid::Uuid;

use super::{OpenMap, value_to_canonical_vec};
use crate::crypto::hash::Hash32;

/// How deep the values under an unknown key nest at most. A value moves one level down when a
/// register logs it, so one at the reader's own limit would be written where nothing reads it.
const MAX_DEPTH: usize = 64;

/// The keys of one map that this build does not know, verbatim.
///
/// Two compare, and order, by what they encode to.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(transparent)]
pub struct Unknown(BTreeMap<String, Value>);

impl Unknown {
    /// Whether there is none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The keys and their values.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.0.iter()
    }

    /// Keep every key of `other`. Where both hold one, the greater encoding wins, so that two
    /// replicas fold to the same whichever goes first.
    pub fn merge(&mut self, other: &Self) {
        merge_unknown(&mut self.0, &other.0);
    }

    /// Keep each key of `replaced` that is not here.
    pub fn carry(&mut self, replaced: &Self) {
        for (key, value) in &replaced.0 {
            self.0.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }

    /// Drop every key, and count them.
    pub fn forget(&mut self) -> usize {
        std::mem::take(&mut self.0).len()
    }

    fn encoded(&self) -> impl Iterator<Item = (&String, Vec<u8>)> {
        self.0
            .iter()
            .map(|(key, value)| (key, value_to_canonical_vec(value)))
    }
}

impl TryFrom<BTreeMap<String, Value>> for Unknown {
    type Error = String;

    /// # Errors
    ///
    /// When a value nests deeper than this build could write it back.
    fn try_from(keys: BTreeMap<String, Value>) -> Result<Self, String> {
        match keys.iter().find(|(_, value)| nests(value, MAX_DEPTH)) {
            Some((key, _)) => Err(format!("unknown key {key} nests too deep to keep")),
            None => Ok(Self(keys)),
        }
    }
}

impl PartialEq for Unknown {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.encoded().eq(other.encoded())
    }
}

impl Eq for Unknown {}

impl PartialOrd for Unknown {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Unknown {
    fn cmp(&self, other: &Self) -> Ordering {
        self.encoded().cmp(other.encoded())
    }
}

/// Whether `value` holds values more than `limit` levels below it.
fn nests(value: &Value, limit: usize) -> bool {
    let below = |value: &Value| limit == 0 || nests(value, limit - 1);
    match value {
        Value::Array(items) => items.iter().any(below),
        Value::Map(entries) => entries.iter().any(|(k, v)| below(k) || below(v)),
        Value::Tag(_, inner) => below(inner),
        _ => false,
    }
}

/// Fold `other`'s unknown keys into `local`. Keys only one side holds are kept; where both hold a
/// key with different values, the value with the greater canonical encoding wins, so the fold is
/// commutative, associative and idempotent like the CRDT fields beside it.
pub(crate) fn merge_unknown(local: &mut BTreeMap<String, Value>, other: &BTreeMap<String, Value>) {
    for (key, theirs) in other {
        match local.get(key) {
            Some(ours) if value_to_canonical_vec(theirs) <= value_to_canonical_vec(ours) => {}
            _ => {
                local.insert(key.clone(), theirs.clone());
            }
        }
    }
}

/// Decode a record that keeps the keys it does not know in a field `unknown: Unknown`, which its
/// `Serialize` flattens, and make it an [`OpenValue`].
///
/// Each other field is named with how it is read: `required`; `optional`, an `Option` that is
/// absent from the wire when `None`; `default`, absent when it has its default; or `bytes`, a
/// required byte string.
macro_rules! open_record {
    ($name:ident $(<$t:ident: $($bound:path),+>)? { $($presence:ident $field:ident,)+ }) => {
        impl<'de $(, $t: $($bound +)+ serde::de::DeserializeOwned)?> serde::Deserialize<'de>
            for $name $(<$t>)?
        {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let mut map = $crate::cbor::OpenMap::deserialize_record(
                    stringify!($name),
                    &[$(stringify!($field)),+],
                    d,
                )?;
                $( let $field =
                    open_record!(@take $presence, map, stringify!($field), D::Error); )+
                Ok(Self { $($field,)+ unknown: map.into_nested_unknown()? })
            }
        }

        impl $(<$t: $($bound +)+ $crate::cbor::OpenValue>)? $crate::cbor::OpenValue
            for $name $(<$t>)?
        {
            fn carry(&mut self, replaced: &Self) {
                $( $crate::cbor::OpenValue::carry(&mut self.$field, &replaced.$field); )+
                self.unknown.carry(&replaced.unknown);
            }

            fn forget_unknown(&mut self) -> usize {
                self.unknown.forget()
                    $( + $crate::cbor::OpenValue::forget_unknown(&mut self.$field) )+
            }
        }
    };
    (@take required, $map:ident, $key:expr, $error:ty) => { $map.take::<_, $error>($key)? };
    (@take optional, $map:ident, $key:expr, $error:ty) => { $map.take_opt::<_, $error>($key)? };
    (@take bytes, $map:ident, $key:expr, $error:ty) => {
        $map.take::<serde_bytes::ByteBuf, $error>($key)?.into_vec()
    };
    (@take default, $map:ident, $key:expr, $error:ty) => {
        $map.take_opt::<_, $error>($key)?.unwrap_or_default()
    };
}

/// An enum with no payload has no keys to know.
macro_rules! closed_value {
    ($($name:ty),+ $(,)?) => { $( impl $crate::cbor::OpenValue for $name {} )+ };
}

/// A value that keeps the keys it does not know. A scalar has none, which is what the defaults
/// say.
pub trait OpenValue {
    /// Keep the unknown keys of `replaced`, the value this one is written over.
    fn carry(&mut self, _replaced: &Self) {}

    /// Drop every unknown key, at every depth, and count them.
    fn forget_unknown(&mut self) -> usize {
        0
    }
}

impl OpenValue for String {}
closed_value!(u8, u16, u32, u64, bool, f64, Uuid, Vec<u8>);

impl<T, const N: usize> OpenValue for [T; N] {}

impl<T: OpenValue> OpenValue for Option<T> {
    fn carry(&mut self, replaced: &Self) {
        if let (Some(value), Some(replaced)) = (self, replaced) {
            value.carry(replaced);
        }
    }

    fn forget_unknown(&mut self) -> usize {
        self.as_mut().map_or(0, OpenValue::forget_unknown)
    }
}

impl OpenValue for Hash32 {}

impl<T> OpenValue for BTreeSet<T> {}

impl<K: Ord, T: OpenValue> OpenValue for BTreeMap<K, T> {
    fn forget_unknown(&mut self) -> usize {
        self.values_mut().map(T::forget_unknown).sum()
    }
}

/// Reads a record's map through `deserialize_struct`, which is what tells a deserializer the
/// record's fields in the order it declares them.
pub(crate) struct RecordVisitor(pub(crate) &'static str);

impl<'de> Visitor<'de> for RecordVisitor {
    type Value = OpenMap;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a {} map", self.0)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OpenMap, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry::<Value, Value>()? {
            entries.push(entry);
        }
        OpenMap::from_entries(self.0, entries)
    }
}

impl OpenMap {
    /// Decode `d` as the record `record`, whose known keys are `fields`.
    ///
    /// # Errors
    ///
    /// As [`deserialize`](Self::deserialize).
    pub fn deserialize_record<'de, D: Deserializer<'de>>(
        record: &'static str,
        fields: &'static [&'static str],
        d: D,
    ) -> Result<Self, D::Error> {
        d.deserialize_struct(record, fields, RecordVisitor(record))
    }

    /// The keys no `take` claimed, as a nested record keeps them.
    ///
    /// # Errors
    ///
    /// When one could not be written back ([`Unknown::try_from`]).
    pub fn into_nested_unknown<E: Error>(self) -> Result<Unknown, E> {
        Unknown::try_from(self.into_unknown()).map_err(E::custom)
    }
}

pub(crate) use closed_value;
pub(crate) use open_record;

#[cfg(test)]
mod tests;
