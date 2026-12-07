//! Allocation-bounded bincode decoding for ledger snapshots.
//!
//! bincode reports the exact element count of a sequence or map to the serde
//! visitor through `SeqAccess::size_hint` / `MapAccess::size_hint`. The count
//! is read straight from the input, so it is attacker-controlled. serde's own
//! collection impls clamp it (`size_hint::cautious`), but `imbl`'s
//! `Vector`/`OrdMap`/`OrdSet`/`HashMap`/`HashSet` deserialisers do
//! `Vec::with_capacity(size_hint)` unclamped. A snapshot that declares a
//! 2^47-element `imbl::Vector` therefore asks the allocator for petabytes and
//! the process aborts (`handle_alloc_error`) instead of returning a decode
//! error.
//!
//! [`deserialize_bounded`] wraps the bincode deserialiser so that every
//! `size_hint` reaching any visitor, at any nesting depth, is clamped to
//! `min(input length, MAX_PREALLOC_ELEMENTS)`. The clamp is only a
//! pre-allocation hint: the collection still grows by `push` as elements are
//! actually decoded, so the decoded value, the accepted byte layout and the
//! error behaviour on short input are unchanged for every valid snapshot.
//! A truncated or lying length now fails with `UnexpectedEof` after at most a
//! bounded allocation.

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use std::fmt;

/// Upper bound on any single collection pre-allocation, in elements.
///
/// Large enough that realistic snapshots (hundreds of thousands of entries)
/// grow with a handful of reallocations; small enough that the worst-case
/// pre-allocation (this many of the largest element type) is a few MiB.
pub(crate) const MAX_PREALLOC_ELEMENTS: usize = 1 << 16;

/// Decode `data` as a fixint-encoded bincode `T`, trailing bytes allowed,
/// with at most `limit` bytes consumed, and with every collection length hint
/// clamped (see the module docs).
///
/// Wire-compatible with
/// `bincode::options().with_fixint_encoding().allow_trailing_bytes().with_limit(limit).deserialize(data)`.
pub(crate) fn deserialize_bounded<T: DeserializeOwned>(
    data: &[u8],
    limit: u64,
) -> Result<T, bincode::Error> {
    use bincode::Options;
    let options = bincode::options()
        .with_fixint_encoding()
        .allow_trailing_bytes()
        .with_limit(limit);
    let mut de = bincode::Deserializer::from_slice(data, options);
    let cap = data.len().min(MAX_PREALLOC_ELEMENTS);
    T::deserialize(Bounded {
        inner: &mut de,
        cap,
    })
}

struct Bounded<D> {
    inner: D,
    cap: usize,
}

struct BoundedVisitor<V> {
    inner: V,
    cap: usize,
}

struct BoundedSeed<S> {
    inner: S,
    cap: usize,
}

struct BoundedSeq<A> {
    inner: A,
    cap: usize,
}

struct BoundedMap<A> {
    inner: A,
    cap: usize,
}

struct BoundedEnum<A> {
    inner: A,
    cap: usize,
}

struct BoundedVariant<A> {
    inner: A,
    cap: usize,
}

macro_rules! fwd_simple {
    ($($method:ident),* $(,)?) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.inner
                .$method(BoundedVisitor { inner: visitor, cap: self.cap })
        }
    )*};
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Bounded<D> {
    type Error = D::Error;

    fwd_simple!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_option,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit_struct(
            name,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_newtype_struct(
            name,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_tuple(
            len,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_tuple_struct(
            name,
            len,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_struct(
            name,
            fields,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_enum(
            name,
            variants,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

macro_rules! fwd_visit {
    ($($method:ident($ty:ty)),* $(,)?) => {$(
        fn $method<E: de::Error>(self, v: $ty) -> Result<Self::Value, E> {
            self.inner.$method(v)
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for BoundedVisitor<V> {
    type Value = V::Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.inner.expecting(f)
    }

    fwd_visit!(
        visit_bool(bool),
        visit_i8(i8),
        visit_i16(i16),
        visit_i32(i32),
        visit_i64(i64),
        visit_i128(i128),
        visit_u8(u8),
        visit_u16(u16),
        visit_u32(u32),
        visit_u64(u64),
        visit_u128(u128),
        visit_f32(f32),
        visit_f64(f64),
        visit_char(char),
        visit_str(&str),
        visit_string(String),
        visit_bytes(&[u8]),
        visit_byte_buf(Vec<u8>),
    );

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        self.inner.visit_borrowed_str(v)
    }

    fn visit_borrowed_bytes<E: de::Error>(self, v: &'de [u8]) -> Result<Self::Value, E> {
        self.inner.visit_borrowed_bytes(v)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        self.inner.visit_some(Bounded {
            inner: d,
            cap: self.cap,
        })
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_unit()
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        self.inner.visit_newtype_struct(Bounded {
            inner: d,
            cap: self.cap,
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, a: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_seq(BoundedSeq {
            inner: a,
            cap: self.cap,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, a: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_map(BoundedMap {
            inner: a,
            cap: self.cap,
        })
    }

    fn visit_enum<A: EnumAccess<'de>>(self, a: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_enum(BoundedEnum {
            inner: a,
            cap: self.cap,
        })
    }
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for BoundedSeed<S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        self.inner.deserialize(Bounded {
            inner: d,
            cap: self.cap,
        })
    }
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for BoundedSeq<A> {
    type Error = A::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        self.inner.next_element_seed(BoundedSeed {
            inner: seed,
            cap: self.cap,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint().map(|n| n.min(self.cap))
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for BoundedMap<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        self.inner.next_key_seed(BoundedSeed {
            inner: seed,
            cap: self.cap,
        })
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.next_value_seed(BoundedSeed {
            inner: seed,
            cap: self.cap,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint().map(|n| n.min(self.cap))
    }
}

impl<'de, A: EnumAccess<'de>> EnumAccess<'de> for BoundedEnum<A> {
    type Error = A::Error;
    type Variant = BoundedVariant<A::Variant>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let cap = self.cap;
        let (value, variant) = self.inner.variant_seed(BoundedSeed { inner: seed, cap })?;
        Ok((
            value,
            BoundedVariant {
                inner: variant,
                cap,
            },
        ))
    }
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for BoundedVariant<A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        self.inner.newtype_variant_seed(BoundedSeed {
            inner: seed,
            cap: self.cap,
        })
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.tuple_variant(
            len,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.struct_variant(
            fields,
            BoundedVisitor {
                inner: visitor,
                cap: self.cap,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bincode::Options;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    /// Every `imbl` collection the snapshot types use, nested under `Option`,
    /// a tuple, an enum variant and a newtype so each visitor-forwarding arm
    /// is exercised.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Probe {
        vector: imbl::Vector<(u64, [u8; 28])>,
        ord_map: imbl::OrdMap<u64, imbl::OrdMap<u32, u8>>,
        ord_set: imbl::OrdSet<u64>,
        hash_map: imbl::HashMap<u64, Option<u64>>,
        hash_set: imbl::HashSet<u64>,
        opt: Option<imbl::Vector<u64>>,
        pair: (u8, imbl::Vector<u64>),
        en: Choice,
        std_map: BTreeMap<u64, imbl::Vector<u8>>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    enum Choice {
        Unit,
        New(imbl::Vector<u64>),
        Tup(u8, imbl::Vector<u64>),
        Rec { v: imbl::Vector<u64> },
    }

    fn plain<T: DeserializeOwned>(data: &[u8]) -> Result<T, bincode::Error> {
        bincode::options()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .deserialize(data)
    }

    fn big_probe() -> Probe {
        // Larger than MAX_PREALLOC_ELEMENTS so the clamp is genuinely active
        // on a valid input.
        let n = (MAX_PREALLOC_ELEMENTS as u64) * 2 + 17;
        Probe {
            vector: (0..n).map(|i| (i, [i as u8; 28])).collect(),
            ord_map: (0..300u64)
                .map(|i| {
                    (
                        i,
                        (0..5u32)
                            .map(|j| (j, j as u8))
                            .collect::<imbl::OrdMap<u32, u8>>(),
                    )
                })
                .collect(),
            ord_set: (0..n).collect(),
            hash_map: (0..n).map(|i| (i, (i % 2 == 0).then_some(i))).collect(),
            hash_set: (0..n).collect(),
            opt: Some((0..n).collect()),
            pair: (7, (0..n).collect()),
            en: Choice::Rec {
                v: (0..n).collect(),
            },
            std_map: (0..4u64).map(|i| (i, (0..9u8).collect())).collect(),
        }
    }

    /// A valid value decodes to exactly what plain bincode produces, including
    /// collections larger than the pre-allocation cap.
    #[test]
    fn valid_input_decodes_identically_to_plain_bincode() {
        let v = big_probe();
        let bytes = bincode::serialize(&v).unwrap();
        let bounded: Probe = deserialize_bounded(&bytes, u64::MAX).unwrap();
        let reference: Probe = plain(&bytes).unwrap();
        assert!(
            bounded == v,
            "bounded decode differs from the encoded value"
        );
        assert!(
            bounded == reference,
            "bounded decode differs from plain bincode"
        );
        for choice in [
            Choice::Unit,
            Choice::New((0..9).collect()),
            Choice::Tup(3, (0..9).collect()),
        ] {
            let b = bincode::serialize(&choice).unwrap();
            assert_eq!(deserialize_bounded::<Choice>(&b, u64::MAX).unwrap(), choice);
        }
    }

    /// A declared length vastly larger than the remaining input is a decode
    /// error for every imbl collection and nesting position. (Plain bincode
    /// aborts the process on these, so they cannot be run against it.)
    #[test]
    fn lying_length_is_an_error_for_every_collection() {
        const HUGE: u64 = 0x0028_0000_0000_0000 / 40;
        let len = HUGE.to_le_bytes();
        let with_len = |prefix: &[u8]| {
            let mut b = prefix.to_vec();
            b.extend_from_slice(&len);
            b
        };
        assert!(
            deserialize_bounded::<imbl::Vector<(u64, [u8; 28])>>(&with_len(&[]), u64::MAX).is_err()
        );
        assert!(deserialize_bounded::<imbl::OrdMap<u64, u64>>(&with_len(&[]), u64::MAX).is_err());
        assert!(deserialize_bounded::<imbl::OrdSet<u64>>(&with_len(&[]), u64::MAX).is_err());
        assert!(deserialize_bounded::<imbl::HashMap<u64, u64>>(&with_len(&[]), u64::MAX).is_err());
        assert!(deserialize_bounded::<imbl::HashSet<u64>>(&with_len(&[]), u64::MAX).is_err());
        // Option tag 1, tuple element, enum variant 1 (newtype), nested map value.
        assert!(
            deserialize_bounded::<Option<imbl::Vector<u64>>>(&with_len(&[1]), u64::MAX).is_err()
        );
        assert!(deserialize_bounded::<(u8, imbl::Vector<u64>)>(&with_len(&[7]), u64::MAX).is_err());
        assert!(deserialize_bounded::<Choice>(&with_len(&[1, 0, 0, 0]), u64::MAX).is_err());
        assert!(deserialize_bounded::<Choice>(&with_len(&[3, 0, 0, 0]), u64::MAX).is_err());
        let mut nested = 1u64.to_le_bytes().to_vec(); // outer map: one entry
        nested.extend_from_slice(&5u64.to_le_bytes()); // key
        nested.extend_from_slice(&len); // inner map: lying length
        assert!(
            deserialize_bounded::<imbl::OrdMap<u64, imbl::OrdMap<u32, u8>>>(&nested, u64::MAX)
                .is_err()
        );
    }
}
