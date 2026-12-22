//! Leaf decode helpers for common Cardano primitives.
//!
//! Each function takes a `&mut Reader<'b>` and returns a specific dugite primitive.
//! These are deliberately simple: one value in, one value out, no era-specific
//! logic. Era-specific semantics (e.g. which fields use `Hash28` vs `Hash32`)
//! live in the era decoder files.
//!
//! ## No implicit hash widening
//!
//! `Hash28` and `Hash32` are **distinct types** in `dugite-primitives`. There is
//! no implicit conversion from one to the other. When a 28-byte hash must be used
//! as a 32-byte map key (e.g. pool IDs in reward distributions), the caller must
//! explicitly call `.to_hash32_padded()` from `dugite_primitives::hash::Hash28`.
//! This constraint is enforced here by providing separate `read_hash28` and
//! `read_hash32` functions with no implicit widening.
//!
//! ## Network ID
//!
//! `read_network_id` returns a raw `u8` (0 = Testnet, 1 = Mainnet). The caller
//! is responsible for interpreting this in the context of the address or header
//! being decoded.

use crate::decode::reader::Reader;
use crate::decode::tree::{into_pairs, read_tree, Frame, Open};
use crate::error::SerializationError;
use dugite_primitives::hash::{Hash, Hash28, Hash32};
use dugite_primitives::transaction::TransactionMetadatum;
use dugite_primitives::value::Lovelace;
use minicbor::data::Type;
use std::collections::BTreeMap;

/// `isMultiAssetSmallEnough` (`Mary/Value.hs:735-745`), checked by `decodeMultiAsset` at EVERY
/// decoder version, on the map as decoded (after the pre-Conway zero pruning):
/// `44 * (number of assets) + 28 * (number of policies) <= 65535`, so a value or a mint the
/// compact representation cannot hold fails the decode ("MultiAsset is too big to compact").
pub(crate) fn check_multiasset_small_enough<A, Q>(
    policies: &BTreeMap<Hash28, BTreeMap<A, Q>>,
) -> Result<(), SerializationError> {
    let assets: usize = policies.values().map(BTreeMap::len).sum();
    if 44 * assets + 28 * policies.len() > 65535 {
        return Err(SerializationError::CborDecode(
            "MultiAsset is too big to compact".into(),
        ));
    }
    Ok(())
}

/// `decodeIntegerBounded64` (`Mary/Value.hs:367-393`), the amount decoder of the mint field:
/// an integer of major type 0 or 1 within `Int64`; anything else, including a value above
/// `2^63 - 1` that fits `Word64`, is a decode error rather than a wrapped value.
pub(crate) fn mint_amount(r: &mut Reader<'_>) -> Result<i64, SerializationError> {
    let v = r.read_int()?;
    i64::try_from(v).map_err(|_| {
        SerializationError::CborDecode(format!(
            "overflow when decoding mint field. min value: {} max value: {} got: {v}",
            i64::MIN,
            i64::MAX
        ))
    })
}

/// The block-body index checks of `AlonzoBlockBody` / `ShelleyBlockBody` (`BlockBody/Internal.hs`):
/// every auxiliary-data key (`auxDataSeqDecoder`, "Some Auxiliarydata index is not in the
/// range") and every `IsValid` index (`unless (all inRange isValIdxs)`, Alonzo and later) must be
/// in `0 .. bodies - 1`.
pub(crate) fn check_block_indices_in_range(
    what: &str,
    indices: impl IntoIterator<Item = u64>,
    bodies: usize,
) -> Result<(), SerializationError> {
    for i in indices {
        if i >= bodies as u64 {
            return Err(SerializationError::CborDecode(format!(
                "Some {what} index is not in the range: 0 .. {} (got {i})",
                bodies as i64 - 1
            )));
        }
    }
    Ok(())
}

/// The `IsValid` flag of each of a block's `bodies` transactions, from its `invalid_transactions`
/// list, refusing a list that is not strictly ascending.
///
/// cardano-ledger `95b369053fd3`, `Alonzo/BlockBody/Internal.hs` builds the flags with
/// `alignedValidFlags` (L282-291):
///
/// ```haskell
/// alignedValidFlags' prev n (x : xs) =
///   Seq.replicate (x - prev - 1) Phase2Valid
///     Seq.>< Phase2Invalid
///     Seq.<| alignedValidFlags' x (n - (x - prev)) xs
/// ```
///
/// That is `Data.Sequence.replicate`, which is `error "replicate takes a nonnegative integer
/// argument"` for a negative count (containers `Data/Sequence/Internal.hs`, unlike
/// `Data.List.replicate`). `x - prev - 1 < 0` exactly when `x <= prev`, so any repeated or
/// descending index makes it fire, and `abbTxs` is strict, so it fires when the block body is
/// decoded: no Haskell node can process such a block. Forgers write ascending lists. For a
/// strictly ascending list the recursion is "invalid exactly at the listed indices".
pub(crate) fn valid_flags_from_ascending(
    bodies: usize,
    invalid_indices: &[u64],
) -> Result<Vec<bool>, SerializationError> {
    let mut flags = vec![true; bodies];
    let mut prev: Option<u64> = None;
    for &x in invalid_indices {
        if prev.is_some_and(|p| x <= p) {
            return Err(SerializationError::CborDecode(format!(
                "invalid_transactions is not strictly ascending (index {x} after {}): \
                 alignedValidFlags: replicate takes a nonnegative integer argument",
                prev.unwrap_or(0)
            )));
        }
        prev = Some(x);
        if let Some(f) = flags.get_mut(x as usize) {
            *f = false;
        }
    }
    Ok(flags)
}

/// The key of a block's auxiliary-data map: an `IntMap` key (`decodeInt`) that must index one of
/// the block's transactions (`auxDataSeqDecoder`, "Some Auxiliarydata index is not in the
/// range"). A transaction count is far below 2^32, so any key above `u32::MAX` is out of range
/// whatever the block holds; it is refused here instead of being narrowed to another index.
pub(crate) fn read_aux_data_key(r: &mut Reader<'_>) -> Result<u32, SerializationError> {
    let key = r.read_uint()?;
    u32::try_from(key).map_err(|_| {
        SerializationError::CborDecode(format!(
            "Some Auxiliarydata index is not in the range of the block's transactions (got {key})"
        ))
    })
}

/// A `uint` that must fit `max`: cborg's range-checked `decodeWord8` / `decodeWord16` /
/// `decodeWord32` (`DecCBOR.hs:166-179`), which fail on an out-of-range value rather than wrap.
pub(crate) fn read_uint_max(
    r: &mut Reader<'_>,
    max: u64,
    ty: &str,
) -> Result<u64, SerializationError> {
    let v = r.read_uint()?;
    if v > max {
        return Err(SerializationError::CborDecode(format!(
            "{v} does not fit a {ty}"
        )));
    }
    Ok(v)
}

/// A `Word16` (`decodeWord16`).
pub(crate) fn read_word16(r: &mut Reader<'_>) -> Result<u64, SerializationError> {
    read_uint_max(r, u64::from(u16::MAX), "Word16")
}

/// A `Word32` (`decodeWord32`); also an `EpochInterval` (`DecCBOR.hs:679`).
pub(crate) fn read_word32(r: &mut Reader<'_>) -> Result<u64, SerializationError> {
    read_uint_max(r, u64::from(u32::MAX), "Word32")
}

/// A Conway-or-later transaction-body field that Haskell's `fieldGuarded` refuses when it is
/// supplied empty (`Conway/TxBody.hs:196-252`, `Dijkstra/TxBody.hs:340-480`):
/// `TxBody: '<field>' must be non-empty when supplied`.
pub(crate) fn require_non_empty(is_empty: bool, field: &str) -> Result<(), SerializationError> {
    if is_empty {
        return Err(SerializationError::CborDecode(format!(
            "TxBody: '{field}' must be non-empty when supplied"
        )));
    }
    Ok(())
}

/// `decodeMetadatum` checks leaf sizes only when `getDecoderVersion > natVersion @2`.
const METADATUM_UNCHECKED_VERSION: u8 = 2;
/// The longest metadatum `bytes` / `text` leaf.
const METADATUM_LEAF_MAX: usize = 64;

/// The longest `Url` / `DnsName` in bytes from decoder version 9 (`BaseTypes.hs:679-697`).
const URL_MAX_BYTES: usize = 128;
/// The longest `Url` / `DnsName` in bytes below decoder version 9.
const URL_MAX_BYTES_BEFORE_V9: usize = 64;

/// Haskell's `Url` and `DnsName` decoder: TEXT only (`decodeString`, so a byte string is an
/// error in every era, and a chunked text string only from decoder version 12), at most 128
/// UTF-8 bytes from decoder version 9 and 64 below it
/// (`ifDecoderVersionAtLeast (natVersion @9) (textDecCBOR 128) (textDecCBOR 64)`,
/// `BaseTypes.hs:679-697`; `textSizeN` counts `lengthWord8`, `:645-655`).
pub(crate) fn read_url_text(r: &mut Reader<'_>, what: &str) -> Result<String, SerializationError> {
    let max = if r.decoder_version() >= 9 {
        URL_MAX_BYTES
    } else {
        URL_MAX_BYTES_BEFORE_V9
    };
    let text = r.read_str_cow()?;
    if text.len() > max {
        return Err(SerializationError::CborDecode(format!(
            "{what}: {} bytes exceed the {max}-byte limit (textSizeN)",
            text.len()
        )));
    }
    Ok(text.into_owned())
}

/// Read a CBOR byte string and interpret it as a `Hash<N>`.
///
/// Returns `SerializationError::InvalidLength` if the byte string is not exactly
/// `N` bytes long.
///
/// # Type parameter
/// `N` is the expected byte count, e.g. 28 or 32. Prefer the named aliases
/// [`read_hash28`] and [`read_hash32`] for clarity.
pub fn read_hash<'b, const N: usize>(r: &mut Reader<'b>) -> Result<Hash<N>, SerializationError> {
    let bytes = r.read_bytes_cow()?;
    if bytes.len() != N {
        return Err(SerializationError::InvalidLength {
            expected: N,
            got: bytes.len(),
        });
    }
    // SAFETY: we just verified bytes.len() == N.
    let arr: [u8; N] =
        bytes
            .as_ref()
            .try_into()
            .map_err(|_| SerializationError::InvalidLength {
                expected: N,
                got: bytes.len(),
            })?;
    Ok(Hash::from_bytes(arr))
}

/// Read a CBOR byte string and interpret it as a 28-byte hash (`Hash28`).
///
/// Returns an error if the byte string is not exactly 28 bytes. Used for:
/// - `PolicyId` (minting policy / script hash in 28-byte form)
/// - `PoolKeyHash` (pool operator key hash)
/// - `GenesisHash`, `GenesisDelegateHash`
/// - DRep key hashes, required signer hashes, committee cold/hot hashes
///
/// When a `Hash28` must be used as a `Hash32` key, the caller must explicitly
/// call `.to_hash32_padded()` — no implicit widening occurs here.
pub fn read_hash28(r: &mut Reader<'_>) -> Result<Hash28, SerializationError> {
    read_hash::<28>(r)
}

/// Read a CBOR byte string and interpret it as a 32-byte hash (`Hash32`).
///
/// Returns an error if the byte string is not exactly 32 bytes. Used for:
/// - `TransactionHash` (tx id)
/// - `BlockHeaderHash`
/// - `DatumHash`
/// - `AuxiliaryDataHash`
/// - `VrfKeyHash`
/// - Epoch nonce
pub fn read_hash32(r: &mut Reader<'_>) -> Result<Hash32, SerializationError> {
    read_hash::<32>(r)
}

/// Read a CBOR uint and interpret it as a Lovelace amount.
///
/// Cardano amounts are always non-negative. A zero value is valid (e.g. deposit
/// return outputs). The maximum ADA supply (45 × 10⁹ ADA = 45 × 10¹⁵ lovelace)
/// fits comfortably in a u64.
pub fn read_lovelace(r: &mut Reader<'_>) -> Result<Lovelace, SerializationError> {
    r.read_uint().map(Lovelace)
}

/// Read a CBOR uint and validate it as a network identifier.
///
/// Returns `0` for Testnet and `1` for Mainnet. Returns an error for any other
/// value — Cardano currently defines only two network IDs.
pub fn read_network_id(r: &mut Reader<'_>) -> Result<u8, SerializationError> {
    let id = r.read_uint()?;
    match id {
        0 | 1 => Ok(id as u8),
        other => Err(SerializationError::CborDecode(format!(
            "read_network_id: invalid network id {other} (expected 0 or 1)"
        ))),
    }
}

/// Haskell `decodeSparse` required-key check for a tx-body map (#1345).
///
/// cardano-ledger-binary `Decoding/Coders.hs` L552-559: after the map is read,
/// `all (\(key, _) -> member key used) required` must hold, otherwise
/// `unusedRequiredKeys` (L642-653) fails with `DecoderErrorCustom
/// "value of type <T>" "field <name> with key <k>, and field ..., not decoded."`.
/// There is no decoder-version gate, so the check applies to every era and
/// protocol version.
///
/// `seen` is a bitmask of the map keys the body carried (bit `k` set for key `k`,
/// keys >= 64 are never required and never recorded). `required` lists
/// `(key, field name)` in Haskell's order. The message reproduces Haskell's
/// `unusedRequiredKeys` wording.
pub(crate) fn require_body_keys(
    type_name: &str,
    seen: u64,
    required: &[(u8, &str)],
) -> Result<(), SerializationError> {
    let missing: Vec<String> = required
        .iter()
        .filter(|(k, _)| seen & (1u64 << *k) == 0)
        .map(|(k, f)| format!("field {f} with key {k}"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(SerializationError::CborDecode(format!(
        "{type_name}: {}, not decoded.",
        missing.join(", and ")
    )))
}

/// Record that tx-body map key `key` was present (see [`require_body_keys`]) and
/// refuse the body if the key was already present.
///
/// Haskell `applyField` (cardano-ledger-binary `Decoding/Coders.hs` L565-572,
/// rev 95b369053fd3) reads the key, and when it is already in the `seen` set fails
/// with `duplicateKey name tag` (L634-640): `DecoderErrorCustom "Duplicate key:"
/// "<k> while decoding type <name>"`. The check runs before the field is looked
/// up and before its value is decoded, and there is no decoder-version gate, so it
/// holds in every era that decodes its body through `SparseKeyed` (Shelley
/// through Conway) and every protocol version. `type_name` is the era's
/// `SparseKeyed` name. Keys >= 64 are never recorded: no era defines one, so the
/// body decoders reject them as unknown on their first occurrence.
#[inline]
pub(crate) fn mark_body_key(
    seen: &mut u64,
    key: u64,
    type_name: &str,
) -> Result<(), SerializationError> {
    if key < 64 {
        if *seen & (1u64 << key) != 0 {
            return Err(SerializationError::CborDecode(format!(
                "Duplicate key: {key} while decoding type {type_name}"
            )));
        }
        *seen |= 1u64 << key;
    }
    Ok(())
}

/// [`mark_body_key`] for a body Haskell decodes with `decodeSparseKeyed`
/// (Dijkstra, top-level and sub-tx).
///
/// `Decoding/Decoder.hs` L1267-1276 (rev 95b369053fd3): `step` reads the key,
/// and `Set.member key seen` fails with `failMsg $ "Duplicate field key " <> show
/// key`, where `failMsg msg = fail $ show name <> ": " <> msg`. The check runs
/// before `decoderByKey`. No decoder-version gate. A repeated UNKNOWN key cannot
/// reach that check: its first occurrence already fails as "Unknown field key".
///
/// `type_name` is the rendering of `show name` for the `TypeName` (`Cardano.Base.
/// Typeable`, cardano-base: `show (typeRep t)`), i.e. the `typeRep` of the decoded
/// type `Annotator (DijkstraTxBodyRaw l DijkstraEra)`, with `l` the promoted
/// `'TopTx` or `'SubTx`. The tick and the exact spacing are GHC's `Show TypeRep`
/// output, written here from reading the source, not captured from a running node.
#[inline]
pub(crate) fn mark_sparse_keyed_body_key(
    seen: &mut u64,
    key: u64,
    type_name: &str,
) -> Result<(), SerializationError> {
    if key < 64 {
        if *seen & (1u64 << key) != 0 {
            return Err(SerializationError::CborDecode(format!(
                "{type_name}: Duplicate field key {key}"
            )));
        }
        *seen |= 1u64 << key;
    }
    Ok(())
}

/// [`mark_body_key`] for a pre-Conway witness-set map (Shelley-Babbage `SparseKeyed`).
///
/// Shelley through Mary decode `ShelleyTxWitsRaw` (`Shelley/TxWits.hs` L242-253, name
/// `"ShelleyTxWitsRaw"`); Alonzo and Babbage decode `AlonzoTxWitsRaw` at decoder version
/// below 12 through `SparseKeyed "AlonzoTxWits"` (`Alonzo/TxWits.hs` L627-628). Both run
/// `applyField` (`Coders.hs` L565-572, cardano-ledger rev 95b369053fd3): a key already
/// seen is `duplicateKey name tag`, before the field is looked up or its value decoded, at
/// every protocol version. The map keys are 0-8, so the `u64` bitmask covers every key a
/// witness set can hold; a larger key is an unknown key and is refused by the caller.
#[inline]
pub(crate) fn mark_witness_set_key(
    seen: &mut u64,
    key: u64,
    era: dugite_primitives::era::Era,
) -> Result<(), SerializationError> {
    use dugite_primitives::era::Era;
    let type_name = match era {
        Era::Byron | Era::Shelley | Era::Allegra | Era::Mary => "ShelleyTxWitsRaw",
        _ => "AlonzoTxWits",
    };
    mark_body_key(seen, key, type_name)
}

/// Read a witness-set script field of a Plutus language that `era` does not have.
///
/// The Alonzo and Babbage witness sets know keys 6 and 7 whatever the era's own languages are
/// (`txWitnessField`, `Alonzo/TxWits.hs` L691-692, cardano-ledger 8af7a3a915). Below decoder
/// version 9 their list is a plain `decodeList` (`scriptDecoder`, L771-779), and the language
/// is checked per element (`mkPlutusScript` in `decodePlutusScript`, `Alonzo/Scripts.hs`
/// L700-702), so an empty list is taken and any element is refused.
pub(crate) fn read_no_plutus_scripts(
    r: &mut Reader<'_>,
    key: u64,
    era: dugite_primitives::era::Era,
) -> Result<(), SerializationError> {
    r.read_array(|_| -> Result<(), SerializationError> {
        Err(SerializationError::CborDecode(format!(
            "witness set key {key}: {era:?} has no such Plutus language"
        )))
    })
    .map(drop)
}

// =========================================================================
// Tests
// =========================================================================

/// Deduplicate decoded redeemers by `(tag, index)` with Haskell's exact
/// collision semantics: **last occurrence wins** (`Map.fromList` — used by
/// cardano-ledger for BOTH the pre-PV9 list wire form and the PV9+ map wire
/// form of the redeemers field; duplicates are deliberately NOT a decode
/// error, see `Cardano.Ledger.Alonzo.TxWits` `RedeemersRaw . Map.fromList`).
///
/// The kept (last) value is placed at the position where its key FIRST
/// appeared, so the relative order of distinct keys is unchanged — for
/// transactions without duplicates this is the identity.
///
/// Why this matters (#753): every downstream Haskell consumer (`totExUnits`
/// for the BBODY `maxBlockExUnits` check and `minfee`,
/// `collectTwoPhaseScriptInputs`/`evalScripts`) operates on the deduplicated
/// Map. Keeping wire duplicates in a Vec double-counted a duplicated mint
/// redeemer's ExUnits in mainnet block 8,826,011 (slot 93,595,649) — dugite
/// computed 20,173,234,420 block steps vs the true 19,214,574,638 and
/// HALTED on a confirmed block — and double-evaluated such scripts in
/// phase-2 (spurious 'budget exhausted' divergences; tx 55519c6d… and the
/// long-unexplained preprod #730 'fixed-delta' residual class).
///
/// The raw redeemers wire bytes are preserved separately by the witness
/// decoders, so script-integrity hashing is unaffected.
pub(crate) fn dedup_redeemers_last_wins(
    redeemers: Vec<dugite_primitives::transaction::Redeemer>,
) -> Vec<dugite_primitives::transaction::Redeemer> {
    use std::collections::HashMap;
    let mut pos: HashMap<(dugite_primitives::transaction::RedeemerTag, u32), usize> =
        HashMap::with_capacity(redeemers.len());
    let mut out: Vec<dugite_primitives::transaction::Redeemer> =
        Vec::with_capacity(redeemers.len());
    for rd in redeemers {
        let key = (rd.tag.clone(), rd.index);
        match pos.get(&key) {
            Some(&i) => out[i] = rd, // last value wins, first position kept
            None => {
                pos.insert(key, out.len());
                out.push(rd);
            }
        }
    }
    out
}

/// The decoder version from which a witness `Set` rejects a duplicate element
/// (`eraProtVerLow @DijkstraEra`).
const NO_DUPLICATE_WITNESSES_VERSION: u8 = 12;

/// Reduce the vkey and bootstrap witnesses of one witness set to the `Set`
/// Haskell holds, exactly as the era's decoder does.
///
/// cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5, `eras/alonzo/impl/
/// src/Cardano/Ledger/Alonzo/TxWits.hs` (`addrWitsSetDecoder`, L613-632) and
/// `eras/shelley/impl/src/Cardano/Ledger/Shelley/TxWits.hs` L237/L249:
///
/// * decoder version below 12 (Shelley through Conway; the version is the
///   era's `eraProtVerLow`, never the live protocol version): `Set.fromList`.
///   `Data.Set.insert` REPLACES an equal element, so of several equal
///   witnesses the LAST one survives.
/// * decoder version 12 (Dijkstra): `decodeNonEmptySetLikeEnforceNoDuplicates`,
///   so an element equal to an earlier one is a decode failure.
///
/// What is "equal" is the element's `Ord`:
///
/// * `WitVKey` (`Keys/WitVKey.hs` L58-68) compares the key hash, then the hash
///   of the signature: equal only for the same key AND the same signature, in
///   which case the two are byte-identical. The same key with two different
///   signatures is TWO elements, and both are verified.
/// * `BootstrapWitness` (`Keys/Bootstrap.hs` L108-109) compares
///   `bootstrapWitKeyHash` alone, so two bootstrap witnesses of one key are
///   equal whatever their signatures, and which one survives decides whether
///   the transaction validates.
///
/// The survivor takes the position the first of its group held, as
/// [`dedup_redeemers_last_wins`] does. A bootstrap witness whose key or
/// signature has the wrong size is not a Haskell set element at all (it fails
/// the decode there; dugite's validation rejects it), so it is never merged
/// into another entry.
pub(crate) fn collapse_address_witnesses(
    era: dugite_primitives::era::Era,
    vkey_witnesses: &mut Vec<dugite_primitives::transaction::VKeyWitness>,
    bootstrap_witnesses: &mut Vec<dugite_primitives::transaction::BootstrapWitness>,
) -> Result<(), SerializationError> {
    use std::collections::{HashMap, HashSet};
    let rejects_duplicates =
        crate::decode::reader::decoder_version_for_era(era) >= NO_DUPLICATE_WITNESSES_VERSION;

    let mut seen: HashSet<(Vec<u8>, Vec<u8>)> = HashSet::with_capacity(vkey_witnesses.len());
    let mut kept = Vec::with_capacity(vkey_witnesses.len());
    for w in std::mem::take(vkey_witnesses) {
        if seen.insert((w.vkey.clone(), w.signature.clone())) {
            kept.push(w);
        } else if rejects_duplicates {
            return Err(SerializationError::CborDecode(
                "witness set: duplicate vkey witness".to_string(),
            ));
        }
    }
    *vkey_witnesses = kept;

    let mut position: HashMap<Hash28, usize> = HashMap::with_capacity(bootstrap_witnesses.len());
    let mut kept: Vec<dugite_primitives::transaction::BootstrapWitness> =
        Vec::with_capacity(bootstrap_witnesses.len());
    for bw in std::mem::take(bootstrap_witnesses) {
        if bw.vkey.len() != 32 || bw.signature.len() != 64 {
            kept.push(bw);
            continue;
        }
        let key = bw.key_hash();
        match position.get(&key) {
            Some(_) if rejects_duplicates => {
                return Err(SerializationError::CborDecode(
                    "witness set: duplicate bootstrap witness".to_string(),
                ));
            }
            Some(&i) => kept[i] = bw,
            None => {
                position.insert(key, kept.len());
                kept.push(bw);
            }
        }
    }
    *bootstrap_witnesses = kept;
    Ok(())
}

// ---------------------------------------------------------------------------
// Transaction metadata (auxiliary data)
// ---------------------------------------------------------------------------

/// Decode a `Metadatum`, mirroring Haskell `decodeMetadatum`
/// (`libs/cardano-ledger-core/src/Cardano/Ledger/Metadata.hs`) token-for-token.
///
/// The reference decoder dispatches on `peekTokenType` and accepts **both** the
/// definite and the indefinite form of every compound token:
///
/// | Haskell `TokenType`                          | dugite `Type`               |
/// |----------------------------------------------|-----------------------------|
/// | `TypeUInt`, `TypeUInt64`                      | `U8`/`U16`/`U32`/`U64`      |
/// | `TypeNInt`, `TypeNInt64`                      | `I8`/`I16`/`I32`/`I64`/`Int`|
/// | `TypeBytes`, `TypeBytesIndef`                 | `Bytes`, `BytesIndef`       |
/// | `TypeString`, `TypeStringIndef`               | `String`, `StringIndef`     |
/// | `TypeListLen`, `TypeListLen64`, `…LenIndef`   | `Array`, `ArrayIndef`       |
/// | `TypeMapLen`, `TypeMapLen64`, `…LenIndef`     | `Map`, `MapIndef`           |
/// | anything else (incl. `TypeTag`)               | error                       |
///
/// Rejecting `TypeTag` is deliberate and matches Haskell: a bignum-tagged
/// integer (tag 2/3) is *not* a valid metadatum even though it denotes an
/// integer. The reference decoder's own comment says as much — "we support
/// -(2^64) .. 2^64-1, but not big integers, not even big integer
/// representation of values within range".
///
/// Chunk strictness inside the indefinite forms is asymmetric upstream, and
/// dugite currently implements the strict side of both:
/// - **text** — `decodeStringIndefLen` calls plain `decodeString`, which is
///   definite-only at every version, so a nested indefinite chunk always
///   fails. dugite matches this unconditionally.
/// - **bytes** — `decodeBytesIndefLen` calls `decCBOR @ByteArray`, i.e.
///   `decodeByteArray`, which is `ifDecoderVersionAtLeast (natVersion @12)`
///   and becomes *lenient* about a nested indefinite chunk at decoder version
///   12 or above. Every live era through Conway is PV9-11, so the strict
///   behaviour here is correct today; revisit alongside the other
///   PV12/Dijkstra work (#1260) before that era goes live.
///
/// This is decode-acceptance only. The **encoder** stays always-definite
/// (`encodeMetadatum` uses `encodeListLen`/`encodeMapLen`, never the indefinite
/// forms) — see the `encode_map_open` pinning note from #932. Round-tripping an
/// indefinite-form metadatum therefore re-encodes it as definite, exactly as
/// Haskell does; auxiliary-data hashing is unaffected because it runs over the
/// original wire bytes captured in `AuxiliaryData::raw_cbor`.
///
/// The 64-byte `bytes`/`text` leaf bound that Haskell applies here (gated on
/// `getDecoderVersion > natVersion @2`, `Metadata.hs:154-185`) is applied at decode time too:
/// a leaf above 64 bytes fails the decode from decoder version 3 (Allegra) on, so the block or
/// transaction carrying it is refused at decode, as in Haskell. A Shelley reader (version 2)
/// does not check. Phase-1 rule 1c.iii (`InvalidMetadata`) stays as the ledger-level rule.
///
/// Shared by every era decoder (Shelley, Alonzo-family, Conway/Dijkstra) so the
/// three copies cannot drift apart again (#937).
pub fn read_metadatum(r: &mut Reader<'_>) -> Result<TransactionMetadatum, SerializationError> {
    // Iterative: Haskell's `decodeMetadatum` has no depth limit (only the 64-byte leaf
    // bound and the transaction size), and a valid transaction nests about 16,000
    // levels. See `decode::tree`.
    read_tree(
        r,
        |r| {
            Ok(match r.peek_major()? {
                Type::Map | Type::MapIndef => {
                    let n = r.read_map_header()?;
                    Open::Branch(Frame::new(MetaKind::Map, true, n, false))
                }
                Type::Array | Type::ArrayIndef => {
                    let n = r.read_array_header()?;
                    Open::Branch(Frame::new(MetaKind::List, false, n, false))
                }
                Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
                    Open::Leaf(TransactionMetadatum::Int(r.read_uint()? as i128))
                }
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Int => {
                    Open::Leaf(TransactionMetadatum::Int(r.read_int()?))
                }
                Type::Bytes | Type::BytesIndef => {
                    let bytes = r.read_bytes_owned()?;
                    // `checkSizes && sizeofByteArray ba > 64`, on the concatenated length
                    // (`Metadata.hs:166-175`).
                    if r.decoder_version() > METADATUM_UNCHECKED_VERSION
                        && bytes.len() > METADATUM_LEAF_MAX
                    {
                        return Err(SerializationError::CborDecode(
                            "bytes .size (0..64): bytestring exceeds 64 bytes".into(),
                        ));
                    }
                    Open::Leaf(TransactionMetadatum::Bytes(bytes))
                }
                Type::String | Type::StringIndef => {
                    let text = r.read_str_owned()?;
                    // `checkSizes && lengthWord8 x > 64`, on the UTF-8 byte length
                    // (`Metadata.hs:176-185`).
                    if r.decoder_version() > METADATUM_UNCHECKED_VERSION
                        && text.len() > METADATUM_LEAF_MAX
                    {
                        return Err(SerializationError::CborDecode(
                            "text .size (0..64): text exceeds 64 bytes".into(),
                        ));
                    }
                    Open::Leaf(TransactionMetadatum::Text(text))
                }
                other => {
                    return Err(SerializationError::CborDecode(format!(
                        "metadatum: unexpected type {other}"
                    )))
                }
            })
        },
        |kind, items| match kind {
            MetaKind::Map => TransactionMetadatum::Map(into_pairs(items)),
            MetaKind::List => TransactionMetadatum::List(items),
        },
    )
}

/// Container kinds of a [`TransactionMetadatum`].
enum MetaKind {
    Map,
    List,
}

/// Decode the top-level `metadata` map (`{ word64 => metadatum }`).
///
/// Accepts both the definite and the indefinite map form: cardano-node 11.0.1
/// emits indefinite-length metadata maps on preview/preprod for some CIP-20
/// message transactions (#673), and Haskell's `encodeMap` switches to the
/// indefinite form above 23 entries (#932).
///
/// The label map is `Map Word64 Metadatum` (`decCBOR` -> `decodeMap`): a repeated label is
/// refused from the reader's decoder version 9 and keeps the LAST value below it
/// ([`Reader::read_decode_map`]). Inside a `Metadatum` a map is a list of pairs, so repeated keys
/// there are never an error (`Metadata.hs` L62 `Map ![(Metadatum, Metadatum)]`, `decodeMapN` L240-257).
pub fn read_metadata_map(
    r: &mut Reader<'_>,
) -> Result<BTreeMap<u64, TransactionMetadatum>, SerializationError> {
    r.read_decode_map(|r| r.read_uint(), |r| read_metadatum(r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::reader::Reader;

    fn cbor_bytes(b: &[u8]) -> Vec<u8> {
        if b.len() <= 23 {
            let mut v = vec![0x40 | b.len() as u8];
            v.extend_from_slice(b);
            v
        } else if b.len() <= 0xff {
            let mut v = vec![0x58, b.len() as u8];
            v.extend_from_slice(b);
            v
        } else {
            let len = b.len() as u16;
            let bytes = len.to_be_bytes();
            let mut v = vec![0x59, bytes[0], bytes[1]];
            v.extend_from_slice(b);
            v
        }
    }

    fn cbor_uint(n: u64) -> Vec<u8> {
        if n <= 23 {
            vec![n as u8]
        } else if n <= 0xff {
            vec![0x18, n as u8]
        } else {
            let b = n.to_be_bytes();
            vec![0x1b, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]
        }
    }

    // -----------------------------------------------------------------------
    // read_hash28
    // -----------------------------------------------------------------------

    #[test]
    fn read_hash28_ok() {
        let bytes = [0xabu8; 28];
        let data = cbor_bytes(&bytes);
        let mut r = Reader::new(&data);
        let h = read_hash28(&mut r).unwrap();
        assert_eq!(h, Hash28::from_bytes([0xab; 28]));
    }

    #[test]
    fn read_hash28_wrong_length_rejected() {
        // 32-byte payload where 28 is expected.
        let data = cbor_bytes(&[0xabu8; 32]);
        let mut r = Reader::new(&data);
        let err = read_hash28(&mut r).unwrap_err();
        assert!(
            matches!(
                err,
                SerializationError::InvalidLength {
                    expected: 28,
                    got: 32
                }
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn read_hash28_short_rejected() {
        let data = cbor_bytes(&[0u8; 27]);
        let mut r = Reader::new(&data);
        assert!(matches!(
            read_hash28(&mut r).unwrap_err(),
            SerializationError::InvalidLength {
                expected: 28,
                got: 27
            }
        ));
    }

    #[test]
    fn read_hash28_empty_rejected() {
        let data = cbor_bytes(&[]);
        let mut r = Reader::new(&data);
        assert!(matches!(
            read_hash28(&mut r).unwrap_err(),
            SerializationError::InvalidLength {
                expected: 28,
                got: 0
            }
        ));
    }

    // -----------------------------------------------------------------------
    // read_hash32
    // -----------------------------------------------------------------------

    #[test]
    fn read_hash32_ok() {
        let bytes = [0xffu8; 32];
        let data = cbor_bytes(&bytes);
        let mut r = Reader::new(&data);
        let h = read_hash32(&mut r).unwrap();
        assert_eq!(h, Hash32::from_bytes([0xff; 32]));
    }

    #[test]
    fn read_hash32_wrong_length_rejected() {
        let data = cbor_bytes(&[0u8; 28]);
        let mut r = Reader::new(&data);
        assert!(matches!(
            read_hash32(&mut r).unwrap_err(),
            SerializationError::InvalidLength {
                expected: 32,
                got: 28
            }
        ));
    }

    #[test]
    fn read_hash32_zero_hash() {
        let data = cbor_bytes(&[0u8; 32]);
        let mut r = Reader::new(&data);
        let h = read_hash32(&mut r).unwrap();
        assert_eq!(h, Hash32::ZERO);
    }

    // -----------------------------------------------------------------------
    // No implicit 28→32 widening
    // -----------------------------------------------------------------------

    #[test]
    fn hash28_to_hash32_requires_explicit_call() {
        // A 28-byte hash cannot be used as Hash32 directly — explicit conversion needed.
        let bytes = [0x01u8; 28];
        let data = cbor_bytes(&bytes);
        let mut r = Reader::new(&data);
        let h28 = read_hash28(&mut r).unwrap();
        // Explicit padded conversion:
        let h32 = h28.to_hash32_padded();
        // First 28 bytes match; last 4 are zero.
        assert_eq!(&h32.as_bytes()[..28], &[0x01; 28]);
        assert_eq!(&h32.as_bytes()[28..], &[0x00; 4]);
    }

    // -----------------------------------------------------------------------
    // read_lovelace
    // -----------------------------------------------------------------------

    #[test]
    fn read_lovelace_zero() {
        let data = cbor_uint(0);
        let mut r = Reader::new(&data);
        assert_eq!(read_lovelace(&mut r).unwrap(), Lovelace(0));
    }

    #[test]
    fn read_lovelace_max_ada_supply() {
        // 45 billion ADA × 10^6 lovelace = 45_000_000_000_000_000
        let supply: u64 = 45_000_000_000_000_000;
        let data = cbor_uint(supply);
        let mut r = Reader::new(&data);
        assert_eq!(read_lovelace(&mut r).unwrap(), Lovelace(supply));
    }

    #[test]
    fn read_lovelace_u64_max() {
        let data = cbor_uint(u64::MAX);
        let mut r = Reader::new(&data);
        assert_eq!(read_lovelace(&mut r).unwrap(), Lovelace(u64::MAX));
    }

    // -----------------------------------------------------------------------
    // read_network_id
    // -----------------------------------------------------------------------

    #[test]
    fn read_network_id_testnet() {
        let data = cbor_uint(0);
        let mut r = Reader::new(&data);
        assert_eq!(read_network_id(&mut r).unwrap(), 0);
    }

    #[test]
    fn read_network_id_mainnet() {
        let data = cbor_uint(1);
        let mut r = Reader::new(&data);
        assert_eq!(read_network_id(&mut r).unwrap(), 1);
    }

    #[test]
    fn read_network_id_invalid_rejected() {
        let data = cbor_uint(2);
        let mut r = Reader::new(&data);
        let err = read_network_id(&mut r).unwrap_err();
        assert!(matches!(err, SerializationError::CborDecode(_)));
        let msg = format!("{err}");
        assert!(msg.contains("invalid network id 2"));
    }

    #[test]
    fn read_network_id_large_invalid() {
        let data = cbor_uint(255);
        let mut r = Reader::new(&data);
        assert!(read_network_id(&mut r).is_err());
    }

    // -----------------------------------------------------------------------
    // read_hash (generic — edge cases)
    // -----------------------------------------------------------------------

    #[test]
    fn read_hash_generic_4_bytes() {
        let data = cbor_bytes(&[0x01, 0x02, 0x03, 0x04]);
        let mut r = Reader::new(&data);
        let h: Hash<4> = read_hash(&mut r).unwrap();
        assert_eq!(h, Hash::from_bytes([0x01, 0x02, 0x03, 0x04]));
    }

    // -----------------------------------------------------------------------
    // read_metadatum — Haskell `decodeMetadatum` parity (#937)
    //
    // Every compound token has a definite and an indefinite wire form, and the
    // reference decoder accepts BOTH. Before #937 dugite accepted only the
    // definite form for nested maps/lists/text (and, in the Shelley and Conway
    // decoders, for nested byte strings), so an on-chain transaction using the
    // indefinite form failed to decode where cardano-node accepts it.
    // -----------------------------------------------------------------------

    use dugite_primitives::transaction::TransactionMetadatum as M;

    fn md(bytes: &[u8]) -> Result<M, SerializationError> {
        read_metadatum(&mut Reader::new(bytes))
    }

    /// Every indefinite form decodes to exactly the value its definite
    /// counterpart does — the whole point of the fix.
    #[test]
    fn indefinite_forms_agree_with_definite() {
        // {"a": 1}  definite 0xa1 vs indefinite 0xbf..0xff
        let def = [0xa1, 0x61, b'a', 0x01];
        let indef = [0xbf, 0x61, b'a', 0x01, 0xff];
        assert_eq!(md(&def).unwrap(), md(&indef).unwrap());
        assert_eq!(
            md(&indef).unwrap(),
            M::Map(vec![(M::Text("a".into()), M::Int(1))])
        );

        // [1, 2]  definite 0x82 vs indefinite 0x9f..0xff
        let def = [0x82, 0x01, 0x02];
        let indef = [0x9f, 0x01, 0x02, 0xff];
        assert_eq!(md(&def).unwrap(), md(&indef).unwrap());
        assert_eq!(md(&indef).unwrap(), M::List(vec![M::Int(1), M::Int(2)]));

        // h'AABBCC'  definite 0x43 vs chunked indefinite 0x5f..0xff
        let def = [0x43, 0xaa, 0xbb, 0xcc];
        let indef = [0x5f, 0x42, 0xaa, 0xbb, 0x41, 0xcc, 0xff];
        assert_eq!(md(&def).unwrap(), md(&indef).unwrap());
        assert_eq!(md(&indef).unwrap(), M::Bytes(vec![0xaa, 0xbb, 0xcc]));

        // "hithx"  definite 0x65 vs chunked indefinite 0x7f..0xff
        let def = [0x65, b'h', b'i', b't', b'h', b'x'];
        let indef = [0x7f, 0x62, b'h', b'i', 0x63, b't', b'h', b'x', 0xff];
        assert_eq!(md(&def).unwrap(), md(&indef).unwrap());
        assert_eq!(md(&indef).unwrap(), M::Text("hithx".into()));
    }

    /// Indefinite chunks concatenate in **wire order**, per
    /// `decodeBytesIndefLen` / `decodeStringIndefLen`.
    #[test]
    fn indefinite_chunks_concatenate_in_wire_order() {
        let indef = [0x5f, 0x41, 0x01, 0x41, 0x02, 0x41, 0x03, 0xff];
        assert_eq!(md(&indef).unwrap(), M::Bytes(vec![0x01, 0x02, 0x03]));

        let indef = [0x7f, 0x61, b'a', 0x61, b'b', 0x61, b'c', 0xff];
        assert_eq!(md(&indef).unwrap(), M::Text("abc".into()));
    }

    /// Empty indefinite containers are legal (immediate break).
    #[test]
    fn empty_indefinite_containers() {
        assert_eq!(md(&[0xbf, 0xff]).unwrap(), M::Map(vec![]));
        assert_eq!(md(&[0x9f, 0xff]).unwrap(), M::List(vec![]));
        assert_eq!(md(&[0x5f, 0xff]).unwrap(), M::Bytes(vec![]));
        assert_eq!(md(&[0x7f, 0xff]).unwrap(), M::Text(String::new()));
    }

    /// The indefinite forms nest arbitrarily deep and mix freely with the
    /// definite ones — the recursion goes back through `read_metadatum`.
    #[test]
    fn deeply_nested_mixed_indefinite() {
        // {"k": [ h'AA', {"z": "yy"} ]} with the outer map, the list and the
        // inner byte/text strings all indefinite, inner map definite.
        let data = [
            0xbf, 0x61, b'k', // {"k":
            0x9f, // [
            0x5f, 0x41, 0xaa, 0xff, // h'AA' (indef)
            0xa1, 0x61, b'z', 0x7f, 0x62, b'y', b'y', 0xff, // {"z": "yy" (indef)}
            0xff, // ]
            0xff, // }
        ];
        assert_eq!(
            md(&data).unwrap(),
            M::Map(vec![(
                M::Text("k".into()),
                M::List(vec![
                    M::Bytes(vec![0xaa]),
                    M::Map(vec![(M::Text("z".into()), M::Text("yy".into()))]),
                ])
            )])
        );
    }

    /// Haskell's `decodeMetadatum` falls through to `decodeError` for
    /// `TypeTag`, so a bignum-tagged integer is NOT a valid metadatum even
    /// though it denotes an integer. dugite must reject it too.
    #[test]
    fn tagged_values_rejected_like_haskell() {
        // tag(2) h'0100000000000000000000' — a positive bignum.
        let bignum = [0xc2, 0x4b, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(md(&bignum).is_err());
        // tag(24) h'01' — CBOR-in-CBOR.
        assert!(md(&[0xd8, 0x18, 0x41, 0x01]).is_err());
    }

    /// Other non-metadatum tokens stay rejected (bool / null / float).
    #[test]
    fn non_metadatum_tokens_rejected() {
        assert!(md(&[0xf5]).is_err()); // true
        assert!(md(&[0xf6]).is_err()); // null
        assert!(md(&[0xfb, 0, 0, 0, 0, 0, 0, 0, 0]).is_err()); // float64
    }

    /// A nested indefinite string whose chunks are themselves indefinite is
    /// rejected, matching `decodeStringIndefLen`'s use of plain `decodeString`.
    #[test]
    fn indefinite_string_chunks_must_be_definite() {
        let data = [0x7f, 0x7f, 0x61, b'a', 0xff, 0xff];
        assert!(md(&data).is_err());
    }

    /// Integers keep working across both signs and all width encodings.
    #[test]
    fn integers_both_signs() {
        assert_eq!(md(&[0x01]).unwrap(), M::Int(1));
        assert_eq!(md(&[0x20]).unwrap(), M::Int(-1));
        assert_eq!(md(&[0x1a, 0x00, 0x01, 0x00, 0x00]).unwrap(), M::Int(65536));
        assert_eq!(
            md(&[0x3b, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap(),
            M::Int(-1_i128)
        );
    }

    /// The top-level `{ word64 => metadatum }` map accepts both header forms,
    /// and its values go through the same recursive decoder.
    #[test]
    fn metadata_map_accepts_both_header_forms() {
        // definite {674: {"msg": "hi"}}
        let def = [
            0xa1, 0x19, 0x02, 0xa2, 0xa1, 0x63, b'm', b's', b'g', 0x62, b'h', b'i',
        ];
        // indefinite outer AND indefinite inner map
        let indef = [
            0xbf, 0x19, 0x02, 0xa2, 0xbf, 0x63, b'm', b's', b'g', 0x62, b'h', b'i', 0xff, 0xff,
        ];
        let a = read_metadata_map(&mut Reader::new(&def)).unwrap();
        let b = read_metadata_map(&mut Reader::new(&indef)).unwrap();
        assert_eq!(a, b);
        assert_eq!(
            b.get(&674),
            Some(&M::Map(vec![(M::Text("msg".into()), M::Text("hi".into()))]))
        );
    }
}

#[cfg(test)]
mod aligned_flags_tests {
    use super::valid_flags_from_ascending;

    /// `alignedValidFlags'` with `Seq.replicate` erroring on a negative count: `None` is the
    /// Haskell `error`.
    fn haskell(bodies: i64, xs: &[i64]) -> Option<Vec<bool>> {
        fn go(prev: i64, n: i64, xs: &[i64]) -> Option<Vec<bool>> {
            match xs {
                // `Seq.replicate n` errors for a negative `n` too
                [] if n < 0 => None,
                [] => Some(vec![true; n as usize]),
                [x, rest @ ..] => {
                    if x - prev - 1 < 0 {
                        return None;
                    }
                    let mut v = vec![true; (x - prev - 1) as usize];
                    v.push(false);
                    v.extend(go(*x, n - (x - prev), rest)?);
                    Some(v)
                }
            }
        }
        let mut v = go(-1, bodies, xs)?;
        v.truncate(bodies as usize);
        Some(v)
    }

    #[test]
    fn matches_the_haskell_recursion_on_every_list_of_small_indices() {
        for bodies in 1usize..=5 {
            let mut lists: Vec<Vec<i64>> = vec![vec![]];
            for _ in 0..4 {
                let mut next = lists.clone();
                for l in &lists {
                    for x in 0..bodies as i64 {
                        let mut m = l.clone();
                        m.push(x);
                        next.push(m);
                    }
                }
                next.sort();
                next.dedup();
                lists = next;
            }
            for l in lists {
                let idx: Vec<u64> = l.iter().map(|x| *x as u64).collect();
                assert_eq!(
                    valid_flags_from_ascending(bodies, &idx).ok(),
                    haskell(bodies as i64, &l),
                    "bodies {bodies}, invalid {l:?}"
                );
            }
        }
    }

    #[test]
    fn a_strictly_ascending_list_flags_exactly_the_listed_indices() {
        assert_eq!(
            valid_flags_from_ascending(4, &[1, 3]).unwrap(),
            vec![true, false, true, false]
        );
        assert_eq!(valid_flags_from_ascending(3, &[]).unwrap(), vec![true; 3]);
    }

    #[test]
    fn repeated_and_descending_lists_are_refused() {
        for l in [&[0u64, 0][..], &[1, 0], &[1, 1], &[0, 1, 1]] {
            let e = valid_flags_from_ascending(2, l).unwrap_err().to_string();
            assert!(e.contains("not strictly ascending"), "{l:?}: {e}");
        }
    }
}
