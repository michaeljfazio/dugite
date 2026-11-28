//! Auxiliary metadata → utxorpc `AuxData.metadata` / `Metadatum`.
//!
//! Cardano transaction metadata is a `Map<u64, Metadatum>` where each
//! `Metadatum` is one of: int, bytes, text, array, map.

use crate::proto::v1beta::cardano as pb;
use dugite_primitives::transaction::{AuxiliaryData, TransactionMetadatum as Metadatum};

/// Map a `Vec<(label, Metadatum)>` (the order-preserving form used by
/// AuxiliaryData) into the proto's `repeated Metadata`.
pub fn aux_data_to_proto(aux: &AuxiliaryData) -> pb::AuxData {
    pb::AuxData {
        metadata: aux
            .metadata
            .iter()
            .map(|(label, datum)| pb::Metadata {
                label: *label,
                value: Some(metadatum_to_proto(datum)),
            })
            .collect(),
        scripts: aux
            .native_scripts
            .iter()
            .map(crate::map::script::native_script_to_proto)
            .map(|ns| pb::Script {
                script: Some(pb::script::Script::Native(ns)),
            })
            .chain(aux.plutus_v1_scripts.iter().map(|b| pb::Script {
                script: Some(pb::script::Script::PlutusV1(b.clone())),
            }))
            .chain(aux.plutus_v2_scripts.iter().map(|b| pb::Script {
                script: Some(pb::script::Script::PlutusV2(b.clone())),
            }))
            .chain(aux.plutus_v3_scripts.iter().map(|b| pb::Script {
                script: Some(pb::script::Script::PlutusV3(b.clone())),
            }))
            .collect(),
    }
}

/// Deepest metadatum nesting mapped structurally into the protobuf message.
///
/// A transaction's metadata may nest about 16,000 levels (Haskell has no limit), but
/// the generated protobuf types are recursive boxes whose encoder and `Drop` recurse
/// on the native stack, and protobuf decoders (prost) refuse nesting past 100. Beyond
/// this depth the remaining subtree is returned as its CBOR bytes in a `bytes`
/// metadatum, which loses nothing: clients can decode the CBOR. This is an RPC output
/// shape only; the ledger stores and validates the full structure.
const MAX_PROTO_DEPTH: usize = 64;

pub fn metadatum_to_proto(m: &Metadatum) -> pb::Metadatum {
    metadatum_to_proto_at(m, 0)
}

fn metadatum_to_proto_at(m: &Metadatum, depth: usize) -> pb::Metadatum {
    use pb::metadatum::Metadatum as Inner;
    let inner = match m {
        // dugite stores Int as i128 (CBOR allows >i64); proto Int is
        // i64. Saturate at extremes — on-chain metadata almost never
        // overflows i64 and clients can verify via native_bytes.
        Metadatum::Int(v) => {
            let clamped = if *v > i64::MAX as i128 {
                i64::MAX
            } else if *v < i64::MIN as i128 {
                i64::MIN
            } else {
                *v as i64
            };
            Inner::Int(clamped)
        }
        Metadatum::Bytes(b) => Inner::Bytes(b.clone()),
        Metadatum::Text(s) => Inner::Text(s.clone()),
        Metadatum::List(_) | Metadatum::Map(_) if depth >= MAX_PROTO_DEPTH => {
            Inner::Bytes(dugite_serialization::encode_metadatum(m))
        }
        Metadatum::List(items) => Inner::Array(pb::MetadatumArray {
            items: items
                .iter()
                .map(|i| metadatum_to_proto_at(i, depth + 1))
                .collect(),
        }),
        Metadatum::Map(pairs) => Inner::Map(pb::MetadatumMap {
            pairs: pairs
                .iter()
                .map(|(k, v)| pb::MetadatumPair {
                    key: Some(metadatum_to_proto_at(k, depth + 1)),
                    value: Some(metadatum_to_proto_at(v, depth + 1)),
                })
                .collect(),
        }),
    };
    pb::Metadatum {
        metadatum: Some(inner),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_metadatum_round_trip() {
        let m = Metadatum::Int(-42);
        let pb_m = metadatum_to_proto(&m);
        match pb_m.metadatum.unwrap() {
            pb::metadatum::Metadatum::Int(v) => assert_eq!(v, -42),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn text_metadatum_round_trip() {
        let m = Metadatum::Text("hello".into());
        let pb_m = metadatum_to_proto(&m);
        match pb_m.metadatum.unwrap() {
            pb::metadatum::Metadatum::Text(s) => assert_eq!(s, "hello"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nested_list_metadatum() {
        let m = Metadatum::List(vec![Metadatum::Int(1), Metadatum::Int(2)]);
        let pb_m = metadatum_to_proto(&m);
        match pb_m.metadatum.unwrap() {
            pb::metadatum::Metadatum::Array(a) => assert_eq!(a.items.len(), 2),
            other => panic!("{other:?}"),
        }
    }

    /// A 16,000-level metadatum (valid on chain) maps without overflowing a 2 MiB
    /// stack; the part below the structural depth is returned as CBOR bytes.
    #[test]
    fn deep_metadatum_maps_on_a_small_stack_and_keeps_the_tail_as_cbor() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut m = Metadatum::Int(0);
                for _ in 0..16_057 {
                    m = Metadatum::List(vec![m]);
                }
                let pb_m = metadatum_to_proto(&m);
                // Walk down to the cut-off and check the tail is the CBOR of the rest.
                let mut cur = &pb_m;
                let mut depth = 0;
                loop {
                    match cur.metadatum.as_ref().unwrap() {
                        pb::metadatum::Metadatum::Array(a) => {
                            cur = &a.items[0];
                            depth += 1;
                        }
                        pb::metadatum::Metadatum::Bytes(b) => {
                            assert_eq!(depth, MAX_PROTO_DEPTH);
                            assert_eq!(b.len(), 16_057 - MAX_PROTO_DEPTH + 1);
                            break;
                        }
                        other => panic!("{other:?}"),
                    }
                }
                // Dropping a message nested at most MAX_PROTO_DEPTH deep is safe.
                drop(pb_m);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
