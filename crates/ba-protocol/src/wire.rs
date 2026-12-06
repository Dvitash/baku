//! Small deserialization helpers shared by the wire envelopes.
//!
//! serde's derived `Deserialize` accepts a struct from a JSON *array* (the
//! sequence form), so `[null, ""]` would decode as `Request { id: None,
//! cmd: "", .. }`. docs/PROTOCOL.md says every envelope is a JSON object, so
//! envelope types deserialize through here and only accept maps.

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, MapAccess, Visitor};
use std::fmt;
use std::marker::PhantomData;

/// Deserialize `T` from `R`, rejecting any input that is not a JSON object.
///
/// `R` mirrors `T`'s fields with a derived `Deserialize`, so field handling
/// (defaults, duplicate fields, unknown fields) stays exactly what serde would
/// do for a struct; only the accepted input shape changes. ``what`` names the
/// envelope in the type error, and the visitor implements `visit_map` alone, so
/// arrays, strings, numbers and `null` are invalid types.
pub(crate) fn deserialize_object<'de, D, T, R>(
    deserializer: D,
    what: &'static str,
) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    R: Deserialize<'de> + Into<T>,
{
    struct ObjectVisitor<T, R> {
        what: &'static str,
        value: PhantomData<fn() -> (T, R)>,
    }

    impl<'de, T, R> Visitor<'de> for ObjectVisitor<T, R>
    where
        R: Deserialize<'de> + Into<T>,
    {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a JSON object ({})", self.what)
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            R::deserialize(MapAccessDeserializer::new(map)).map(Into::into)
        }
    }

    deserializer.deserialize_map(ObjectVisitor::<T, R> {
        what,
        value: PhantomData,
    })
}
