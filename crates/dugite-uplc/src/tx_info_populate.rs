//! Translation helpers: `dugite_primitives` → `crate::script_context`.
//!
//! Phase-2 evaluation needs to lift a decoded `dugite_primitives::Transaction`
//! into the per-version `TxInfoV1/V2/V3` shape Plutus validators observe.
//! Each field has a small structural translation:
//!
//! | dugite-primitives           | dugite-uplc::script_context        |
//! |-----------------------------|------------------------------------|
//! | `Address`                   | [`script_context::Address`]        |
//! | `Value` / mint              | [`PlutusValue`]                    |
//! | `Withdrawal`                | `(StakingCredential, BigInt)`      |
//! | `(SlotNo, SlotNo)` interval | [`PosixTimeRange`]                 |
//! | `TransactionInput`          | [`TxOutRef`]                       |
//! | `TransactionOutput`         | [`TxOut`]                          |
//!
//! This module currently lands the **field-level** translation helpers
//! plus their unit tests. The per-version `TxInfo` builders that
//! consume these helpers land in UPLC-9 part 3b.

use crate::data::Data;
use crate::phase_two::{ContextError, PhaseTwoError, SlotConfig};
use crate::script_context::{
    Address as PlAddress, AssetEntry, Credential as PlCredential, OutputDatum as PlOutputDatum,
    PlutusValue, PosixTimeRange, PubKeyHash, ScriptHash, StakingCredential, TxId, TxInInfo, TxOut,
    TxOutRef,
};
use dugite_primitives::address::Address as PrimAddress;
use dugite_primitives::credentials::{Credential as PrimCred, Pointer as PrimPointer};
use dugite_primitives::hash::blake2b_224_tagged;
use dugite_primitives::transaction::{
    OutputDatum as PrimOutputDatum, PlutusData as PrimPlutusData, ScriptRef as PrimScriptRef,
    TransactionInput as PrimTxIn, TransactionOutput as PrimTxOut, Withdrawal as PrimWithdrawal,
};
use dugite_primitives::value::Value as PrimValue;
use num_bigint::BigInt;
use std::collections::BTreeMap;

/// Plutus / native script hash domain tags (matches the Haskell reference
/// in `Cardano.Ledger.Hashes`):
///
/// | tag | language        |
/// |-----|-----------------|
/// |  0  | NativeScript    |
/// |  1  | PlutusV1        |
/// |  2  | PlutusV2        |
/// |  3  | PlutusV3        |
///
/// The hash domain is always `blake2b_224(tag || preimage)`.
/// For Plutus scripts, `preimage` is the **raw script bytes** (the
/// inner content of the CBOR bstr, NOT CBOR-encoded). For native
/// scripts, `preimage` is the CBOR-encoded native script.
const SCRIPT_TAG_NATIVE: u8 = 0;
const SCRIPT_TAG_PLUTUS_V1: u8 = 1;
const SCRIPT_TAG_PLUTUS_V2: u8 = 2;
const SCRIPT_TAG_PLUTUS_V3: u8 = 3;
/// PlutusV4 hash-prefix byte (Dijkstra, issue #475 Phase 5).
const SCRIPT_TAG_PLUTUS_V4: u8 = 4;

/// Translate a dugite primitive [`PrimCred`] into the Plutus
/// `Credential` shape Plutus scripts observe.
///
/// The two cases map straight across: `VerificationKey(h) → PubKey(h)`,
/// `Script(h) → Script(h)`. Both wrap a 28-byte hash so the byte copy
/// is exact.
pub fn credential_to_plutus(cred: &PrimCred) -> PlCredential {
    match cred {
        PrimCred::VerificationKey(h) => PlCredential::PubKey(hash28_to_array(h)),
        PrimCred::Script(h) => PlCredential::Script(hash28_to_array(h)),
    }
}

/// Translate a dugite primitive [`PrimAddress`] into the Plutus
/// `Address` shape.
///
/// Returns an error for Byron addresses: Plutus validators cannot
/// observe Byron addresses because they do not carry payment/stake
/// credentials in the post-Shelley sense. cardano-node treats Byron
/// outputs as un-spendable by Plutus scripts; mirroring that here
/// avoids producing a Plutus address that lies about the underlying
/// credentials.
pub fn address_to_plutus(addr: &PrimAddress) -> Result<PlAddress, PhaseTwoError> {
    match addr {
        PrimAddress::Base(base) => Ok(PlAddress {
            payment: credential_to_plutus(&base.payment),
            staking: Some(StakingCredential::Hash(credential_to_plutus(&base.stake))),
        }),
        PrimAddress::Enterprise(ent) => Ok(PlAddress {
            payment: credential_to_plutus(&ent.payment),
            staking: None,
        }),
        PrimAddress::Pointer(ptr) => Ok(PlAddress {
            payment: credential_to_plutus(&ptr.payment),
            staking: Some(pointer_to_plutus(&ptr.pointer)),
        }),
        // Reward addresses don't appear as tx outputs and can't host a
        // Plutus script. If we somehow see one in this translation
        // surface a typed error rather than synthesising a fake
        // payment credential.
        PrimAddress::Reward(_) => Err(PhaseTwoError::Internal(
            "address_to_plutus: reward address cannot host a tx output".to_string(),
        )),
        PrimAddress::Byron(_) => Err(PhaseTwoError::Internal(
            "address_to_plutus: Byron address cannot be observed by Plutus".to_string(),
        )),
    }
}

/// Translate a primitive pointer (slot, tx_index, cert_index) into the
/// Plutus `StakingCredential::Pointer` shape.
fn pointer_to_plutus(p: &PrimPointer) -> StakingCredential {
    StakingCredential::Pointer {
        slot: p.slot,
        tx: p.tx_index,
        cert: p.cert_index,
    }
}

/// Translate a primitive `Value` (coin + multi-asset BTreeMap) into a
/// `PlutusValue`. The ADA entry is emitted under the canonical empty
/// policy + empty asset-name, matching `PlutusV3.V1.Value`'s
/// `singleton "" "" lovelace` convention.
///
/// Policies and asset names are emitted in BTreeMap iteration order,
/// which is lexicographic by byte string — identical to the canonical
/// CBOR order Plutus validators expect.
pub fn value_to_plutus(value: &PrimValue) -> PlutusValue {
    let mut policies: Vec<(ScriptHash, Vec<AssetEntry>)> = Vec::new();
    let lovelace = BigInt::from(value.coin.0);
    // ADA policy = `0x00..00` (28 zero bytes); asset name = empty.
    policies.push(([0u8; 28], vec![(Vec::new(), lovelace)]));
    for (policy_id, assets) in &value.multi_asset {
        let mut asset_entries: Vec<AssetEntry> = Vec::with_capacity(assets.len());
        for (asset_name, amount) in assets {
            asset_entries.push((asset_name.0.clone(), BigInt::from(*amount)));
        }
        policies.push((hash28_to_array(policy_id), asset_entries));
    }
    PlutusValue { policies }
}

/// Translate a mint map (i64 amounts; can be negative for burns) into
/// a `PlutusValue`. Unlike [`value_to_plutus`], **no ADA entry is
/// emitted** — minting/burning ADA is impossible.
pub fn mint_to_plutus(
    mint: &BTreeMap<
        dugite_primitives::hash::Hash28,
        BTreeMap<dugite_primitives::value::AssetName, i64>,
    >,
) -> PlutusValue {
    let mut policies: Vec<(ScriptHash, Vec<AssetEntry>)> = Vec::with_capacity(mint.len());
    for (policy_id, assets) in mint {
        let mut asset_entries: Vec<AssetEntry> = Vec::with_capacity(assets.len());
        for (asset_name, amount) in assets {
            asset_entries.push((asset_name.0.clone(), BigInt::from(*amount)));
        }
        policies.push((hash28_to_array(policy_id), asset_entries));
    }
    PlutusValue { policies }
}

/// Convert a [`PrimWithdrawal`] into the Plutus `(StakingCredential, BigInt)`
/// shape that V1/V2 TxInfo expose in their `wdrl` field.
///
/// The withdrawal's `reward_account` is a 29-byte reward-address blob:
/// `[ header_byte; key_or_script_hash(28) ]`. We parse it via
/// [`PrimAddress::from_bytes`] and unwrap the stake credential. Plutus
/// validators only observe the credential, not the network byte.
pub fn withdrawal_to_plutus(
    w: &PrimWithdrawal,
) -> Result<(StakingCredential, BigInt), PhaseTwoError> {
    let addr = PrimAddress::from_bytes(&w.reward_account).map_err(|e| {
        PhaseTwoError::Internal(format!("withdrawal_to_plutus: reward_account: {e}"))
    })?;
    let stake = match addr {
        PrimAddress::Reward(r) => r.stake,
        other => {
            return Err(PhaseTwoError::Internal(format!(
                "withdrawal_to_plutus: expected Reward address, got {other:?}"
            )));
        }
    };
    let cred = credential_to_plutus(&stake);
    Ok((StakingCredential::Hash(cred), BigInt::from(w.amount.0)))
}

/// Byron-era slot length in milliseconds. cardano-ledger converts a slot to
/// POSIXTime via the full multi-era `EpochInfo` (`slotToPOSIXTime` →
/// `epochInfoSlotToUTCTime`), which is piecewise: each slot is resolved in the
/// era whose `[boundSlot, eraEnd)` contains it, using THAT era's slot length.
/// Byron's `eraSlotLength` is `genesisSlotLength` (Byron `ProtocolParameters.
/// slotDuration`), which is 20_000 ms on every Cardano network that has a Byron
/// era (mainnet + preprod); Byron-less networks (preview, Conway-genesis
/// devnets) have `slot_zero_offset == 0`, so no slot ever falls below the pivot
/// and this constant is unused there.
const BYRON_SLOT_LENGTH_MS: i128 = 20_000;

/// Convert a slot number to POSIX milliseconds using the supplied
/// [`SlotConfig`], matching cardano-ledger's `slotToPOSIXTime` byte-exact
/// (`libs/cardano-ledger-core/src/Cardano/Ledger/Plutus/TxInfo.hs`).
///
/// Plutus' `TxInfo.valid_range` is expressed in POSIX milliseconds since the
/// Unix epoch. The conversion is PIECEWISE across eras, but for any Cardano
/// network both the Byron line and the Shelley+ line meet exactly at the pivot
/// `(slot_zero_offset, network_start)` — Shelley starts at the slot/time Byron
/// ends — so a single signed expression covers both regimes:
///
/// ```text
/// posix_ms = network_start_unix_seconds * 1000
///          + (slot - slot_zero_offset) * slot_length_for_era(slot)
/// ```
///
/// where `slot_length_for_era` is the Shelley slot length (`slot_length_ms`)
/// at/after the pivot and the Byron slot length ([`BYRON_SLOT_LENGTH_MS`])
/// before it. For a Byron slot `(slot - slot_zero_offset)` is negative, so the
/// product walks backward from `network_start` at the Byron rate — exactly what
/// the Haskell multi-era `EpochInfo` produces (e.g. preprod slot 1000 →
/// `1655769600000 - 85400*20000 = 1654061600000`). The previous single-era form
/// rejected `slot < slot_zero_offset`, which incorrectly failed every tx whose
/// `validity_interval_start`/`ttl` references a pre-Shelley slot.
pub fn slot_to_posix_ms(slot: u64, sc: &SlotConfig) -> Result<i128, PhaseTwoError> {
    // Mirror Haskell `Ouroboros.Consensus.HardFork.History.Qry.guardEnd`:
    // a slot `s` is past the horizon iff `s >= boundSlot eraEnd`. When
    // `safe_zone_horizon_slot` is `None`, the era is treated as unbounded
    // (mirrors `EraEnd EraUnbounded` / `UnsafeIndefiniteSafeZone`).
    if let Some(horizon) = sc.safe_zone_horizon_slot {
        if slot >= horizon {
            return Err(PhaseTwoError::TimeTranslationPastHorizon { slot, horizon });
        }
    }
    // Piecewise slot length: Byron rate below the Shelley pivot, Shelley rate
    // at/after it. `slot_zero_offset` IS the Shelley start slot; everything
    // before it is the Byron era (uniform 20s slots).
    let slot_len_ms: i128 = if slot >= sc.slot_zero_offset {
        sc.slot_length_ms as i128
    } else {
        BYRON_SLOT_LENGTH_MS
    };
    let rel = (slot as i128) - (sc.slot_zero_offset as i128);
    let delta_ms = rel * slot_len_ms;
    let start_ms = (sc.network_start_unix_seconds as i128) * 1_000;
    start_ms
        .checked_add(delta_ms)
        .ok_or_else(|| PhaseTwoError::Internal("slot_to_posix_ms: i128 overflow".to_string()))
}

/// Translate a slot-based `(validity_start, ttl)` tuple into the Plutus
/// [`PosixTimeRange`].
///
/// `validity_start = None` leaves the lower bound open (`-∞`).
/// `ttl = None` leaves the upper bound open (`+∞`). Both bounds, when
/// present, are converted via [`slot_to_posix_ms`].
pub fn valid_range_to_posix(
    validity_start: Option<u64>,
    ttl: Option<u64>,
    sc: &SlotConfig,
) -> Result<PosixTimeRange, PhaseTwoError> {
    let lower = validity_start
        .map(|s| slot_to_posix_ms(s, sc))
        .transpose()?;
    let upper = ttl.map(|s| slot_to_posix_ms(s, sc)).transpose()?;
    Ok(PosixTimeRange { lower, upper })
}

/// Translate a primitive `TransactionInput` into the Plutus `TxOutRef`.
pub fn input_to_outref(input: &dugite_primitives::transaction::TransactionInput) -> TxOutRef {
    TxOutRef {
        tx_id: tx_hash_to_array(&input.transaction_id),
        idx: input.index as u64,
    }
}

/// Translate a primitive `TransactionId` (`Hash32`) into the Plutus
/// `TxId` byte array.
pub fn tx_hash_to_array(h: &dugite_primitives::hash::Hash<32>) -> TxId {
    h.0
}

/// Translate a 28-byte primitive hash into the Plutus 28-byte array.
fn hash28_to_array(h: &dugite_primitives::hash::Hash<28>) -> [u8; 28] {
    h.0
}

/// Translate a list of required-signer key hashes into the Plutus
/// `signatories` field of `TxInfo`.
pub fn required_signers_to_plutus(signers: &[dugite_primitives::hash::Hash28]) -> Vec<PubKeyHash> {
    signers.iter().map(hash28_to_array).collect()
}

/// Translate a primitive [`PrimPlutusData`] value into the crate-local [`Data`].
/// The two enums are structurally identical (`Constr` / `Map` / `List` /
/// `Integer->I` / `Bytes->B`); this is a pure structural rewrite with no semantic
/// interpretation.
///
/// Iterative, with an explicit work stack. Datums and redeemers reach this function
/// straight from the wire, and Haskell puts no depth limit on them (plutus-core
/// `decodeData`), so a valid transaction can carry about 16,000 levels of nesting;
/// a recursive rewrite overflows a 2 MiB worker stack. The result is assembled
/// bottom-up exactly as `Data::clone` is: children are pushed in reverse so they
/// land on `out` in source order.
pub fn plutus_data_to_data(p: &PrimPlutusData) -> Data {
    enum Task<'a> {
        Descend(&'a PrimPlutusData),
        BuildConstr(u64, usize),
        BuildList(usize),
        BuildMap(usize),
    }
    let mut tasks: Vec<Task<'_>> = vec![Task::Descend(p)];
    let mut out: Vec<Data> = Vec::new();
    while let Some(task) = tasks.pop() {
        match task {
            Task::Descend(node) => match node {
                PrimPlutusData::Constr(tag, fields) => {
                    tasks.push(Task::BuildConstr(*tag, fields.len()));
                    tasks.extend(fields.iter().rev().map(Task::Descend));
                }
                PrimPlutusData::List(items) => {
                    tasks.push(Task::BuildList(items.len()));
                    tasks.extend(items.iter().rev().map(Task::Descend));
                }
                PrimPlutusData::Map(entries) => {
                    tasks.push(Task::BuildMap(entries.len()));
                    for (k, v) in entries.iter().rev() {
                        tasks.push(Task::Descend(v));
                        tasks.push(Task::Descend(k));
                    }
                }
                PrimPlutusData::Integer(n) => out.push(Data::I(n.clone().into())),
                PrimPlutusData::Bytes(b) => out.push(Data::B(b.clone().into())),
            },
            Task::BuildConstr(tag, n) => {
                let args = out.split_off(out.len() - n);
                out.push(Data::constr(tag, args));
            }
            Task::BuildList(n) => {
                let items = out.split_off(out.len() - n);
                out.push(Data::List(items.into()));
            }
            Task::BuildMap(n) => {
                let flat = out.split_off(out.len() - 2 * n);
                let mut entries = Vec::with_capacity(n);
                let mut it = flat.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    entries.push((k, v));
                }
                out.push(Data::Map(entries.into()));
            }
        }
    }
    match out.pop() {
        Some(root) => root,
        // Every completed subtree pushes exactly one node, and `p` is one subtree.
        None => unreachable!("conversion always reduces to exactly one root node"),
    }
}

/// Translate a primitive [`PrimOutputDatum`] into the Plutus
/// [`script_context::OutputDatum`] shape.
///
/// `DatumHash(h)` is byte-copied. `InlineDatum { data, .. }` recursively
/// translates `data` via [`plutus_data_to_data`]; the `raw_cbor` side
/// channel is dropped at this layer — Plutus validators only observe
/// the structural `Data` value, not its on-the-wire byte form.
pub fn output_datum_to_plutus(d: &PrimOutputDatum) -> PlOutputDatum {
    match d {
        PrimOutputDatum::None => PlOutputDatum::None,
        PrimOutputDatum::DatumHash(h) => PlOutputDatum::Hash(h.0),
        PrimOutputDatum::InlineDatum { data, .. } => {
            PlOutputDatum::Inline(plutus_data_to_data(data))
        }
    }
}

/// Compute the 28-byte hash of a [`PrimScriptRef`] using the Cardano
/// `blake2b_224(tag || preimage)` script-hash domain.
///
/// | variant         | tag  | preimage                       |
/// |-----------------|------|--------------------------------|
/// | `NativeScript`  | 0x00 | original CBOR of the script     |
/// | `PlutusV1(bs)`  | 0x01 | `bs` verbatim                   |
/// | `PlutusV2(bs)`  | 0x02 | `bs` verbatim                   |
/// | `PlutusV3(bs)`  | 0x03 | `bs` verbatim                   |
///
/// A native script is hashed over the bytes it was decoded from, as Haskell's
/// `hashScript` hashes `originalBytes` of the `Timelock` `MemoBytes`
/// (cardano-ledger f649f975 `libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs:603-608`).
/// Only a script built locally, with no original bytes, falls back to
/// [`dugite_serialization::encode::encode_native_script`]; a re-encode of a
/// script written with indefinite-length arrays hashes differently (#1275).
pub fn script_ref_hash(s: &PrimScriptRef) -> ScriptHash {
    match s {
        PrimScriptRef::NativeScript { script, raw_cbor } => match raw_cbor {
            Some(bytes) => blake2b_224_tagged(SCRIPT_TAG_NATIVE, bytes).0,
            None => {
                let cbor = dugite_serialization::encode::encode_native_script(script);
                blake2b_224_tagged(SCRIPT_TAG_NATIVE, &cbor).0
            }
        },
        PrimScriptRef::PlutusV1(bytes) => blake2b_224_tagged(SCRIPT_TAG_PLUTUS_V1, bytes).0,
        PrimScriptRef::PlutusV2(bytes) => blake2b_224_tagged(SCRIPT_TAG_PLUTUS_V2, bytes).0,
        PrimScriptRef::PlutusV3(bytes) => blake2b_224_tagged(SCRIPT_TAG_PLUTUS_V3, bytes).0,
        PrimScriptRef::PlutusV4(bytes) => blake2b_224_tagged(SCRIPT_TAG_PLUTUS_V4, bytes).0,
    }
}

/// Translate a primitive [`PrimTxOut`] into the Plutus [`TxOut`].
///
/// `reference_script` is populated from `out.script_ref` via
/// [`script_ref_hash`] when present, matching what Plutus validators
/// observe via `TxOut.referenceScript` in V2+ contexts.
pub fn output_to_plutus(out: &PrimTxOut) -> Result<TxOut, PhaseTwoError> {
    Ok(TxOut {
        address: address_to_plutus(&out.address)?,
        value: value_to_plutus(&out.value),
        datum: output_datum_to_plutus(&out.datum),
        reference_script: out.script_ref.as_ref().map(script_ref_hash),
    })
}

/// Resolve a primitive [`PrimTxIn`] against a list of already-decoded
/// resolved-UTxO entries (the `(TransactionInput, TransactionOutput,
/// raw_cbor)` triples produced by
/// [`crate::phase_two::decode_phase_two_inputs`]).
///
/// Returns [`PhaseTwoError::UtxoDecode`] if `input` does not appear in
/// `resolved` — meaning the ledger handed the evaluator a tx whose
/// inputs reference UTxOs it did not also supply, which always
/// indicates a caller-side bug rather than adversarial input.
pub fn input_to_txininfo(
    input: &PrimTxIn,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
) -> Result<TxInInfo, PhaseTwoError> {
    for (resolved_in, resolved_out, _raw) in resolved {
        if resolved_in.transaction_id == input.transaction_id && resolved_in.index == input.index {
            return Ok(TxInInfo {
                out_ref: input_to_outref(input),
                resolved: output_to_plutus(resolved_out)?,
            });
        }
    }
    Err(PhaseTwoError::UtxoDecode(format!(
        "input_to_txininfo: tx input {tx}@{idx} not in resolved-utxo map",
        tx = hex::encode(input.transaction_id.0),
        idx = input.index,
    )))
}

/// Index `resolved` by `PrimTxIn` for O(1)-average lookup, used by
/// [`inputs_to_txininfos`]/[`inputs_to_txininfos_v1`] (#844) to avoid
/// re-scanning the whole `resolved` slice for every tx input —
/// `input_to_txininfo`'s linear scan is O(len(resolved)) per call, so
/// resolving all of a tx's inputs one-by-one was O(inputs · resolved),
/// quadratic in a Plutus-dense, many-input transaction. `PrimTxIn`
/// derives `Hash`/`Eq`, so this is a direct borrowed-key index — no
/// extra allocation of the keys themselves.
fn index_resolved(
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
) -> std::collections::HashMap<&PrimTxIn, usize> {
    // First-occurrence-wins (via `entry().or_insert()`, NOT a plain
    // `collect()` which would be last-wins) — matches the original
    // linear scan's semantics exactly in the (should-never-happen,
    // caller-side-bug) case of a duplicate `PrimTxIn` in `resolved`.
    let mut index = std::collections::HashMap::with_capacity(resolved.len());
    for (i, (txin, _, _)) in resolved.iter().enumerate() {
        index.entry(txin).or_insert(i);
    }
    index
}

/// Same contract as [`input_to_txininfo`], but resolves `input` via a
/// pre-built [`index_resolved`] index instead of a linear scan.
fn input_to_txininfo_indexed(
    input: &PrimTxIn,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
    index: &std::collections::HashMap<&PrimTxIn, usize>,
) -> Result<TxInInfo, PhaseTwoError> {
    match index.get(input) {
        Some(&i) => Ok(TxInInfo {
            out_ref: input_to_outref(input),
            resolved: output_to_plutus(&resolved[i].1)?,
        }),
        None => Err(PhaseTwoError::UtxoDecode(format!(
            "input_to_txininfo: tx input {tx}@{idx} not in resolved-utxo map",
            tx = hex::encode(input.transaction_id.0),
            idx = input.index,
        ))),
    }
}

/// Sort a slice of inputs into the canonical `Set TxIn` order that
/// cardano-ledger uses for `inputsTxBodyL`, `refInputsTxBodyL`, etc.
///
/// Haskell's `Ord TxIn` compares `TxId` (the raw 32 hash bytes,
/// big-endian memcmp) then `TxIx` (Word16, numeric). Rust's derived
/// `Ord` on [`PrimTxIn`] does exactly this: `transaction_id: Hash<32>`
/// is compared via `[u8; 32]`'s lexicographic byte order, then
/// `index: u32` numerically. Using `.sort()` on a Vec<PrimTxIn>
/// therefore produces byte-exact alignment with
/// `Set.lookupIndex`/`Set.elemAt` in the Haskell ledger.
///
/// This sort must be applied before any redeemer-index lookup
/// (`alonzoRedeemerPointer` / `conwayRedeemerPointer`) and before
/// building `txInfoInputs` / `txInfoReferenceInputs` in the Plutus
/// `ScriptContext`.
pub fn sort_inputs(inputs: &[PrimTxIn]) -> Vec<PrimTxIn> {
    let mut sorted = inputs.to_vec();
    sorted.sort();
    // cardano-ledger's `inputsTxBodyL` is a `Set TxIn`, so duplicate TxIns in
    // the wire CBOR array collapse to one. Both the `Spending` redeemer pointer
    // (`Set.elemAt idx`) and `txInfoInputs` index into that DEDUPED set — a tx
    // whose wire inputs repeat a TxIn must present the smaller, deduped list to
    // Plutus, or the redeemer index lands on the wrong input (observed on real
    // preprod txs: "spent output's address is not script-locked").
    sorted.dedup();
    sorted
}

/// `checkReferenceInputsNotDisjointFromInputs` (cardano-ledger 12.0.1 `Conway/TxInfo.hs`): a step of
/// the translation for PlutusV3, from protocol version 11, and for PlutusV4. Both are sorted.
pub(crate) fn check_reference_inputs_are_disjoint(
    inputs: &[PrimTxIn],
    reference_inputs: &[PrimTxIn],
) -> Result<(), PhaseTwoError> {
    let both = reference_inputs
        .iter()
        .filter(|input| inputs.binary_search(input).is_ok());
    let both: Vec<String> = both.map(ToString::to_string).collect();
    if both.is_empty() {
        return Ok(());
    }
    Err(PhaseTwoError::Context(
        ContextError::ReferenceInputsNotDisjointFromInputs(both),
    ))
}

/// Resolve a slice of inputs **in the order given** into a
/// `Vec<TxInInfo>`.
///
/// **Call site responsibility:** callers that construct `txInfoInputs`
/// or `txInfoReferenceInputs` (i.e., all three `populate_tx_info_vN`
/// functions) must pass a sorted slice produced by [`sort_inputs`].
/// The sorted order is the canonical `Set TxIn` order that Haskell's
/// `inputsTxBodyL` presents, and is required for Plutus `Spending`
/// redeemer index resolution to be byte-exact with cardano-ledger's
/// `alonzoRedeemerPointer` / `conwayRedeemerPointer`.
pub fn inputs_to_txininfos(
    inputs: &[PrimTxIn],
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
) -> Result<Vec<TxInInfo>, PhaseTwoError> {
    let index = index_resolved(resolved);
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        out.push(input_to_txininfo_indexed(input, resolved, &index)?);
    }
    Ok(out)
}

/// Era-aware output translation for the Alonzo/PlutusV1 `txInfoOutputs`
/// quirk (#837 item 3).
///
/// Haskell reference (`Cardano.Ledger.Alonzo.Plutus.TxInfo`,
/// `EraPlutusTxInfo 'PlutusV1 AlonzoEra`):
///
/// ```haskell
/// -- A mistake was made in Alonzo of filtering out Byron addresses, so we
/// -- need to preserve this behavior by only retaining the Just case:
/// PV1.txInfoOutputs = mapMaybe transTxOut $ F.toList (txBody ^. outputsTxBodyL)
/// ```
///
/// i.e. Alonzo silently DROPS Byron-addressed outputs from the V1
/// `TxInfo` rather than failing the translation. Babbage's own
/// `EraPlutusTxInfo 'PlutusV1 BabbageEra` instance (reused unchanged by
/// Conway) instead hard-errors with `ByronTxOutInContext` — Alonzo was
/// the only era where V1 ran with this lenient behavior, so gating on
/// `era == Era::Alonzo` fully captures the Haskell era-vs-instance
/// dispatch (V1 remains runnable in later eras, but under a DIFFERENT,
/// strict `EraPlutusTxInfo` instance). Only Byron outputs are filtered
/// pre-emptively; any other `address_to_plutus` failure (e.g. a Reward
/// address, which should never legitimately appear as a tx output)
/// still propagates as a hard error.
pub fn outputs_to_plutus_v1(
    outputs: &[PrimTxOut],
    era: dugite_primitives::era::Era,
) -> Result<Vec<TxOut>, PhaseTwoError> {
    if era == dugite_primitives::era::Era::Alonzo {
        outputs
            .iter()
            .filter(|o| !matches!(o.address, PrimAddress::Byron(_)))
            .map(output_to_plutus)
            .collect()
    } else {
        outputs.iter().map(output_to_plutus).collect()
    }
}

/// Era-aware input resolution mirroring [`outputs_to_plutus_v1`] for
/// `txInfoInputs` (#837 item 3): in Alonzo, an input whose RESOLVED
/// output carries a Byron address is dropped from `TxInfoV1::inputs`
/// rather than failing the translation (`catMaybes txInsMaybes` in the
/// Haskell source). Every other era keeps the hard error. A genuinely
/// unresolved input (not in `resolved` at all) still surfaces the usual
/// [`PhaseTwoError::UtxoDecode`] regardless of era.
pub fn inputs_to_txininfos_v1(
    inputs: &[PrimTxIn],
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
    era: dugite_primitives::era::Era,
) -> Result<Vec<TxInInfo>, PhaseTwoError> {
    if era != dugite_primitives::era::Era::Alonzo {
        return inputs_to_txininfos(inputs, resolved);
    }
    let index = index_resolved(resolved);
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        let byron_resolved_output = index
            .get(input)
            .is_some_and(|&i| matches!(resolved[i].1.address, PrimAddress::Byron(_)));
        if byron_resolved_output {
            continue;
        }
        out.push(input_to_txininfo_indexed(input, resolved, &index)?);
    }
    Ok(out)
}

/// Conway-only field-presence gate mirroring cardano-ledger's
/// `guardConwayFeaturesForPlutusV1V2` (#818). Must run before building
/// EITHER the V1 or V2 context — Haskell calls it unconditionally at the
/// top of BOTH the `EraPlutusTxInfo 'PlutusV1 ConwayEra` and
/// `'PlutusV2 ConwayEra` `toPlutusTxInfo` instances, so it fires whenever
/// ANY V1/V2 script needs to run in the tx, regardless of that script's
/// OWN purpose — even a plain spending script fails if the tx body ALSO
/// carries a non-empty `voting_procedures`/`proposal_procedures`, a
/// non-zero treasury donation, or a `current_treasury_value`.
///
/// These body fields are Conway-only on the wire (structurally
/// empty/absent on every pre-Conway transaction), so this check is safe
/// to run unconditionally across all eras rather than threading an era
/// parameter through — it is a no-op pre-Conway.
///
/// A failure here is a `CollectErrors`-class hard rejection of the WHOLE
/// transaction (`Cardano.Ledger.Alonzo.Plutus.Evaluate.CollectErrors`,
/// via `BadTranslation`), evaluated BEFORE the tx's declared `is_valid`
/// flag is even consulted — categorically different from a normal
/// phase-2 script-evaluation failure. `PhaseTwoError::Internal` already
/// classifies this way (`is_script_evaluation_failure() == false`).
///
/// Haskell reference (`eras/conway/impl/src/Cardano/Ledger/Conway/TxInfo.hs`,
/// `guardConwayFeaturesForPlutusV1V2`):
/// ```haskell
/// unless (null $ unVotingProcedures votingProcedures) $
///   Left $ inject $ VotingProceduresFieldNotSupported @era votingProcedures
/// unless (null proposalProcedures) $
///   Left $ inject $ ProposalProceduresFieldNotSupported @era proposalProcedures
/// unless (treasuryDonation == Coin 0) $
///   Left $ inject $ TreasuryDonationFieldNotSupported @era treasuryDonation
/// case currentTreasuryValue of
///   SNothing -> Right ()
///   SJust treasury -> Left $ inject $ CurrentTreasuryFieldNotSupported @era treasury
/// ```
/// `treasuryDonation` is a VALUE check (`== Coin 0` passes, including an
/// explicit-but-zero donation); `currentTreasuryValue` is a STRUCTURAL
/// presence check (`SJust` fails for ANY wrapped amount, including
/// `SJust (Coin 0)`) — do not conflate the two.
pub fn guard_conway_features_for_v1v2(
    tx: &dugite_primitives::transaction::Transaction,
) -> Result<(), PhaseTwoError> {
    if !tx.body.voting_procedures.is_empty() {
        return Err(PhaseTwoError::Context(
            super::phase_two::ContextError::VotingProceduresFieldNotSupported,
        ));
    }
    if !tx.body.proposal_procedures.is_empty() {
        return Err(PhaseTwoError::Context(
            super::phase_two::ContextError::ProposalProceduresFieldNotSupported,
        ));
    }
    if tx.body.donation.map(|d| d.0).unwrap_or(0) != 0 {
        return Err(PhaseTwoError::Context(
            super::phase_two::ContextError::TreasuryDonationFieldNotSupported(
                tx.body.donation.map(|d| d.0).unwrap_or(0),
            ),
        ));
    }
    if tx.body.treasury_value.is_some() {
        return Err(PhaseTwoError::Context(
            super::phase_two::ContextError::CurrentTreasuryFieldNotSupported(
                tx.body.treasury_value.map(|d| d.0).unwrap_or(0),
            ),
        ));
    }
    Ok(())
}

/// `guardDijkstraFeaturesForPlutusV1toV3` (cardano-ledger 12.0.1 `Dijkstra/TxInfo.hs:436-489`):
/// what Dijkstra adds to a body and no context before PlutusV4 can hold. It is asked before
/// anything of the context is built (V3), or right after [`guard_conway_features_for_v1v2`], for
/// any script of these languages that runs. The first one is reported.
pub fn guard_dijkstra_features_for_v1_to_v3(
    tx: &dugite_primitives::transaction::Transaction,
) -> Result<(), PhaseTwoError> {
    use super::phase_two::ContextError as E;
    use dugite_primitives::credentials::Credential::Script;
    let body = &tx.body;
    let unsupported = [
        (
            !body.direct_deposits.is_empty(),
            E::DirectDepositsNotSupported,
        ),
        (
            !body.account_balance_intervals.is_empty(),
            E::AccountBalanceIntervalsNotSupported,
        ),
        (
            !body.starting_account_balance_intervals.is_empty(),
            E::StartingAccountBalanceIntervalsNotSupported,
        ),
        (
            !body.required_top_level_guards.is_empty(),
            E::RequiredTopLevelGuardsNotSupported,
        ),
        (
            body.guards.iter().any(|guard| matches!(guard, Script(_))),
            E::GuardScriptHashesNotSupported,
        ),
    ];
    let first = unsupported.into_iter().find(|(present, _)| *present);
    first.map_or(Ok(()), |(_, error)| Err(PhaseTwoError::Context(error)))
}

/// V1-only per-output/per-input restrictions (#818), era-matrixed exactly
/// per cardano-ledger's Babbage-vs-Conway `transTxOutV1` divergence.
/// Babbage's `transTxOutV1` checks reference-script presence, inline-datum
/// presence, AND (separately) a blanket "any reference inputs at all"
/// rule. Conway defines its OWN `transTxOutV1`/`transTxInInfoV1`
/// (module-local, NOT reused from Babbage) that DROPS the
/// reference-script check and the blanket reference-inputs check, but
/// KEEPS the inline-datum check — applied uniformly to regular inputs,
/// reference inputs (translated then discarded, since `PV1.TxInfo` has no
/// reference-inputs field), and created outputs. V2 is fully exempt from
/// all of these in every era; do not call this for V2.
///
/// Haskell reference:
/// ```haskell
/// -- Babbage (eras/babbage/impl/.../Babbage/TxInfo.hs)
/// transTxOutV1 txOutSource txOut = do
///   when (isSJust (txOut ^. referenceScriptTxOutL)) $
///     Left $ inject $ ReferenceScriptsNotSupported @era txOutSource
///   when (isSJust (txOut ^. dataTxOutL)) $
///     Left $ inject $ InlineDatumsNotSupported @era txOutSource
///   ...
/// -- (separately, Babbage only) unless (Set.null refInputs) $
/// --   Left (ReferenceInputsNotSupported refInputs)
///
/// -- Conway (eras/conway/impl/.../Conway/TxInfo.hs, module-local override)
/// transTxOutV1 txOutSource txOut = do
///   when (isSJust (txOut ^. dataTxOutL)) $
///     Left $ inject $ InlineDatumsNotSupported @era txOutSource
///   ...
/// -- no reference-script check, no blanket reference-inputs check
/// ```
///
/// Alonzo carries neither inline datums nor reference scripts/inputs on
/// the wire at all, so bucketing it with Babbage below is a no-op for
/// genuine Alonzo transactions — these checks only ever fire from
/// Babbage onward.
pub fn check_v1_output_restrictions(
    tx: &dugite_primitives::transaction::Transaction,
    resolved: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
) -> Result<(), PhaseTwoError> {
    use crate::phase_two::TxOutSource;
    use dugite_primitives::era::Era;
    let conway_or_later = tx.era >= Era::Conway;

    // Babbage-only blanket rule: ANY reference input at all fails V1,
    // regardless of content. Conway drops this (dead code from Conway's
    // perspective — a V1 script may freely have reference inputs; they
    // are simply invisible to `PV1.TxInfo`, translated then discarded).
    if !conway_or_later && !tx.body.reference_inputs.is_empty() {
        return Err(PhaseTwoError::Internal(
            "V1 ScriptContext: tx body carries reference_inputs, which pre-Conway V1 TxInfo \
             cannot represent (ReferenceInputsNotSupported)"
                .to_string(),
        ));
    }

    let resolve = |input: &PrimTxIn| -> Option<&PrimTxOut> {
        resolved
            .iter()
            .find(|(i, _, _)| i.transaction_id == input.transaction_id && i.index == input.index)
            .map(|(_, out, _)| out)
    };

    // One output, in the order Haskell's `transTxOutV1` tests it: reference
    // script (Babbage only), inline datum, then a Byron address.
    //
    //   Conway/TxInfo.hs:336-341
    //     transTxOutV1 txOutSource txOut = do
    //       when (isSJust (txOut ^. dataTxOutL)) $
    //         Left $ inject $ Babbage.InlineDatumsNotSupported @era txOutSource
    //       case Alonzo.transTxOut txOut of
    //         Nothing -> Left $ inject $ Babbage.ByronTxOutInContext @era txOutSource
    //         Just plutusTxOut -> Right plutusTxOut
    //
    // Alonzo's own instance silently DROPS Byron outputs (`mapMaybe`/`catMaybes`),
    // so only Alonzo is exempt from the Byron refusal.
    let check_output = |out: &PrimTxOut, source: TxOutSource| -> Result<(), PhaseTwoError> {
        if !conway_or_later && out.script_ref.is_some() {
            return Err(PhaseTwoError::Internal(
                "V1 ScriptContext: an input or output carries a reference script, which \
                 pre-Conway V1 TxInfo cannot represent (ReferenceScriptsNotSupported)"
                    .to_string(),
            ));
        }
        if matches!(
            out.datum,
            dugite_primitives::transaction::OutputDatum::InlineDatum { .. }
        ) {
            return Err(PhaseTwoError::Context(
                super::phase_two::ContextError::InlineDatumsNotSupported(source),
            ));
        }
        if tx.era != Era::Alonzo && matches!(out.address, PrimAddress::Byron(_)) {
            return Err(PhaseTwoError::ByronTxOutInContext(source));
        }
        Ok(())
    };
    let from_input = |input: &PrimTxIn| TxOutSource::FromInput {
        tx_id: input.transaction_id.0,
        index: input.index,
    };

    // Haskell's walk (Conway/TxInfo.hs:431-437): spending inputs (`Set` order),
    // THEN reference inputs (`Set` order; translated with the same V1 function
    // and discarded, `PV1.TxInfo` has no reference-input field), THEN outputs
    // (index order). The first `Left` wins. A reference input that does not
    // resolve is covered by the standard `UtxoDecode` contract elsewhere in the
    // pipeline (`resolved` holds every input the tx references), so a missing
    // entry here is skipped rather than raising a new error class.
    for input in sort_inputs(&tx.body.inputs) {
        if let Some(out) = resolve(&input) {
            check_output(out, from_input(&input))?;
        }
    }
    if conway_or_later {
        for input in sort_inputs(&tx.body.reference_inputs) {
            if let Some(out) = resolve(&input) {
                check_output(out, from_input(&input))?;
            }
        }
    }
    for (index, out) in tx.body.outputs.iter().enumerate() {
        check_output(
            out,
            TxOutSource::FromOutput {
                index: index as u32,
            },
        )?;
    }
    Ok(())
}

/// Translate a 32-byte padded required-signer hash back to its
/// 28-byte Plutus `PubKeyHash`.
///
/// `dugite_primitives::TransactionBody::required_signers` stores each
/// 28-byte addr_keyhash padded to 32 bytes via
/// `Hash28::to_hash32_padded()` (the trailing 4 bytes are zero). The
/// padding is purely an internal representation choice; the on-chain
/// value is the 28-byte prefix. Plutus validators observe the 28-byte
/// `PubKeyHash` directly, so we unpad here.
fn padded_signer_to_pubkeyhash(h: &dugite_primitives::hash::Hash<32>) -> PubKeyHash {
    let mut out = [0u8; 28];
    out.copy_from_slice(&h.0[..28]);
    out
}

/// Translate the full `required_signers` field (`Vec<Hash<32>>` —
/// each entry is a 28-byte addr_keyhash padded to 32 bytes) into the
/// Plutus `signatories` list (`Vec<PubKeyHash>`).
///
/// Haskell builds `txInfoSignatories` (identically for PlutusV1/V2/V3) as
/// `transKeyHash <$> Set.toList (txBody ^. reqSignerHashesTxBodyG)`, i.e. the
/// `Set (KeyHash 'Witness)` rendered in ascending `Ord` order with duplicates
/// removed. `Ord (KeyHash h)` compares the underlying 28-byte hash bytes
/// lexicographically, which is exactly the derived `Ord` of `PubKeyHash`
/// (`[u8; 28]`). So we sort + dedup the 28-byte form to reproduce `Set.toList`
/// byte-for-byte — the same canonicalisation dugite already applies to its
/// other Set-like `TxInfo` fields (inputs, withdrawals, datums, voters); the
/// on-wire `required_signers` is decoded as a `Vec` in wire order (no dedup),
/// so this is where the set semantics must be restored.
pub fn required_signers_to_plutus_padded(
    signers: &[dugite_primitives::hash::Hash<32>],
) -> Vec<PubKeyHash> {
    let mut out: Vec<PubKeyHash> = signers.iter().map(padded_signer_to_pubkeyhash).collect();
    out.sort();
    out.dedup();
    out
}

/// Translate the resolved-UTxO triples that
/// [`crate::phase_two::decode_phase_two_inputs`] produces back into
/// the `(PrimTxIn, PrimTxOut, Vec<u8>)` shape this module's helpers
/// expect. The translation is a no-op `clone` — kept as a named
/// helper so call sites read clearly.
pub fn resolved_utxos(
    triples: &[(PrimTxIn, PrimTxOut, Vec<u8>)],
) -> Vec<(PrimTxIn, PrimTxOut, Vec<u8>)> {
    triples.to_vec()
}

/// Compute the blake2b_256 hash of the canonical CBOR encoding of
/// `data`. This is the same datum-hash domain used by the ledger to
/// match `OutputDatum::DatumHash(h)` references back to inline-datum
/// payloads in the tx witness set.
fn datum_hash(data: &Data) -> Result<[u8; 32], PhaseTwoError> {
    let cbor = data
        .to_cbor()
        .map_err(|e| PhaseTwoError::Internal(format!("datum_hash: data.to_cbor: {e}")))?;
    Ok(dugite_primitives::hash::blake2b_256(&cbor).0)
}

/// Extract the witness-set's `plutus_data` list into the
/// `Vec<([u8; 32], Data)>` shape TxInfoV3/V2 expose. Each entry is
/// `(datum_hash(d), d)`.
///
/// Datum hashes **must** be computed over each witness datum's *original*
/// CBOR bytes, never a re-encoding. Haskell memoises the raw bytes
/// (`MemoBytes`/`Data`) and hashes those. On-chain datums are frequently
/// non-canonical (general `Constr` tag-102 form for small indices,
/// definite-length field arrays, non-minimal integers, …) that a structural
/// re-encode cannot reproduce — so a re-hash diverges from the on-chain datum
/// hash, and any script that does `findDatum`/`findDatumHash` over `txInfoData`
/// silently fails to resolve the entry (an `error` with no trace). We therefore
/// hash the preserved per-element raw spans, mirroring the Phase-1 datum-witness
/// check in `dugite-ledger`; we fall back to a canonical re-encode only when no
/// original bytes are available (e.g. datums the node constructs itself).
///
/// Per CLAUDE.md / `lib.rs` §1, this never panics on malformed Data —
/// the upstream CBOR decoder produced typed `PlutusData` values, so
/// the only failure mode is the in-house `Data::to_cbor` encoder
/// itself, which we surface as `PhaseTwoError::Internal`.
pub fn datums_to_plutus(
    plutus_data: &[PrimPlutusData],
    raw_plutus_data_cbor: Option<&[u8]>,
) -> Result<Vec<([u8; 32], Data)>, PhaseTwoError> {
    let spans = raw_plutus_data_cbor
        .and_then(dugite_serialization::plutus_data_element_spans)
        .filter(|spans| spans.len() == plutus_data.len());
    let mut out: Vec<([u8; 32], Data)> = Vec::with_capacity(plutus_data.len());
    for (i, d) in plutus_data.iter().enumerate() {
        let translated = plutus_data_to_data(d);
        let h = match &spans {
            Some(spans) => dugite_primitives::hash::blake2b_256(&spans[i]).0,
            None => datum_hash(&translated)?,
        };
        out.push((h, translated));
    }
    // `txInfoData` is built from the witness `TxDats = Map DataHash (Data era)`
    // in cardano-ledger, so the datum entries are ordered ascending by datum
    // hash (lexicographic over the 32 raw hash bytes — `Ord DataHash`), NOT in
    // witness-set wire order. A script that folds/looks-up the datum map pays a
    // different ExUnit cost when the order differs, so emit it sorted to match
    // cardano-node byte-exact. Cf. cardano-ledger `transTxInfoData` over
    // `Map.toList (unTxDats …)`. (V1 AssocList and V2 AssocMap both consume
    // this ordering.)
    out.sort_by_key(|(hash, _)| *hash);
    // `TxDats = Map DataHash (Data era)` — keyed by datum hash, so duplicate
    // witness datums (the same datum supplied more than once, e.g. when one
    // input AND one output reference the same datum hash) collapse to a SINGLE
    // entry. dugite stores the witness `plutus_data` as a `Vec`, so dedup by
    // hash here to match `Map.toList (unTxDats …)` byte-exact. Cf. cardano-ledger
    // `transTxWitsDatums = transDataPair <$> Map.toList (txWits ^. datsTxWitsL .
    // unTxDatsL)` and `newtype TxDats era = … Map DataHash (Data era)`.
    out.dedup_by_key(|(hash, _)| *hash);
    Ok(out)
}

/// Order a tx's `withdrawals` map in **ledger** `Map RewardAccount Coin`
/// order and project each entry to its stake [`PrimCred`] + amount.
///
/// The dugite `withdrawals` field is a `BTreeMap<Vec<u8>, Lovelace>` keyed by
/// the 29-byte reward-account blob (`[header || hash28]`). `BTreeMap`
/// iteration is in raw-blob lex order, whose header high-nibble puts key
/// accounts (`0xE_`) before script accounts (`0xF_`) ⇒ **Key < Script** —
/// the OPPOSITE of the ledger `RewardAccount` Ord
/// (`(Network, Credential Script<Key, hash)`). Every Plutus `txInfoWdrl`
/// map and the `Rewarding` `redeemerPointerInverse` index space follow the
/// ledger order. The ordering itself is the shared
/// `dugite_primitives::redeemer_order::cmp_reward_account_ledger` (network,
/// then Script < Key, then 28-byte hash), the same one Phase 1 uses to index
/// `Reward` redeemers.
pub fn ledger_ordered_withdrawals(
    wdrl: &BTreeMap<Vec<u8>, dugite_primitives::value::Lovelace>,
) -> Result<Vec<(PrimCred, dugite_primitives::value::Lovelace)>, PhaseTwoError> {
    let mut out: Vec<(PrimCred, dugite_primitives::value::Lovelace)> =
        Vec::with_capacity(wdrl.len());
    for reward_account in
        dugite_primitives::redeemer_order::ledger_ordered_withdrawal_accounts(wdrl)
    {
        let amount = &wdrl[reward_account];
        let addr = PrimAddress::from_bytes(reward_account).map_err(|e| {
            PhaseTwoError::Internal(format!("ledger_ordered_withdrawals: reward_account: {e}"))
        })?;
        let stake = match addr {
            PrimAddress::Reward(r) => r.stake,
            other => {
                return Err(PhaseTwoError::Internal(format!(
                    "ledger_ordered_withdrawals: expected Reward address, got {other:?}"
                )));
            }
        };
        out.push((stake, *amount));
    }
    Ok(out)
}

/// Translate the V1/V2 `withdrawals` map into the
/// `Vec<(StakingCredential, BigInt)>` shape Plutus TxInfo exposes.
///
/// Iteration order matches the **PLUTUS** `Credential` Ord (`Key < Script`,
/// then 28-byte hash) — NOT the ledger `Map RewardAccount Coin` order
/// (Script < Key). This is byte-exact with cardano-ledger's V1/V2 builder:
/// `Cardano.Ledger.Alonzo.Plutus.TxInfo.transWithdrawals` folds the ledger
/// withdrawals into a FRESH `Map StakingCredential Integer` keyed by the
/// Plutus `StakingCredential`, then `transTxBodyWithdrawals` calls
/// `Map.toList` on it — RE-sorting by the Plutus `Credential` derived Ord
/// (`PubKeyCredential | ScriptCredential` ⇒ Key < Script). Babbage's
/// `TxInfo.hs` sets BOTH `PV1.txInfoWdrl` and `PV2.txInfoWdrl` from
/// `Alonzo.transTxBodyWithdrawals txBody` (V2 only wraps it with
/// `unsafeFromList`, which does NOT re-sort the already-Plutus-ordered list).
///
/// dugite's *derived* [`PrimCred`] Ord (`VerificationKey(0) < Script(1)`,
/// then hash) equals the Plutus `Credential` Ord exactly, so we sort each
/// `(stake_credential, amount)` pair by `a.0.cmp(&b.0)` — NOT `cmp_ledger`.
/// All reward accounts in a single tx share one network, so the network
/// component of any address-level order is constant and need not enter the
/// key. (Cf. [`ledger_ordered_withdrawals`], which is Script < Key and is
/// the correct order for the V3 `txInfoWdrl` builder and the `Rewarding`
/// `redeemerPointerInverse` index space.)
pub fn withdrawals_to_plutus(
    wdrl: &BTreeMap<Vec<u8>, dugite_primitives::value::Lovelace>,
) -> Result<Vec<(StakingCredential, BigInt)>, PhaseTwoError> {
    // Fold into a last-wins map keyed by the DERIVED `StakingCredential`
    // (#844): two DISTINCT raw reward-account blobs differing only in
    // their network-id bit decode to the SAME credential (`stake` drops
    // the network component). Haskell's translation targets a genuine
    // `Map StakingCredential Integer` — built by iterating the ledger's
    // `Map RewardAccount Coin` in ascending key order and folding into a
    // fresh map — so a later entry (larger raw reward-account bytes)
    // overwrites an earlier one for the same credential, rather than the
    // two coexisting as separate `txInfoWdrl` entries. `BTreeMap::insert`
    // during a `wdrl` (already ascending-order) walk gives exactly this
    // last-wins semantics, and its `PrimCred`-keyed iteration order below
    // is ALSO already the correct Plutus `Credential` Ord (Key < Script,
    // then 28-byte hash — equals the DERIVED `PrimCred` Ord, NOT
    // `cmp_ledger`), so no separate sort is needed. Unreachable on a
    // phase-1-valid tx (`WrongNetworkWithdrawal` already rejects a
    // wrong-network reward account), but `wdrl` is adversarial input.
    let mut by_cred: BTreeMap<PrimCred, dugite_primitives::value::Lovelace> = BTreeMap::new();
    for (reward_account, amount) in wdrl {
        let addr = PrimAddress::from_bytes(reward_account).map_err(|e| {
            PhaseTwoError::Internal(format!("withdrawals_to_plutus: reward_account: {e}"))
        })?;
        let stake = match addr {
            PrimAddress::Reward(r) => r.stake,
            other => {
                return Err(PhaseTwoError::Internal(format!(
                    "withdrawals_to_plutus: expected Reward address, got {other:?}"
                )));
            }
        };
        by_cred.insert(stake, *amount);
    }
    let mut out = Vec::with_capacity(by_cred.len());
    for (stake, amount) in by_cred {
        let cred = credential_to_plutus(&stake);
        out.push((StakingCredential::Hash(cred), BigInt::from(amount.0)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::address::{
        BaseAddress, EnterpriseAddress, PointerAddress, RewardAddress,
    };
    use dugite_primitives::credentials::Pointer as PrimPointer;
    use dugite_primitives::hash::Hash;
    use dugite_primitives::network::NetworkId;
    use dugite_primitives::transaction::{PlutusData as PrimPD, TransactionInput, Withdrawal};
    use dugite_primitives::value::{AssetName, Lovelace};

    /// `txInfoData` keys MUST be computed over each witness datum's *original*
    /// CBOR bytes, never a re-encoding — otherwise a script that resolves a
    /// datum by hash (`findDatum`) over `txInfoData` silently fails (an `error`
    /// term with no trace). On-chain datums are routinely encoded in the
    /// general `Constr` tag-102 form for small constructor indices, which a
    /// canonical re-encode (compact tag-121+) cannot reproduce.
    ///
    /// Regression for the mainnet Alonzo no-trace "script returned Error term"
    /// divergence: `Constr 1 []` stored as tag-102 (`d8 66 82 01 80`) must hash
    /// to `blake2b256(d8668201_80)`, NOT `blake2b256(d87a80)` (the compact form).
    #[test]
    fn txinfo_data_hashed_over_original_tag102_bytes_not_reencode() {
        use dugite_primitives::hash::blake2b_256;
        // Witness plutus_data array = array(1) of one tag-102 `Constr 1 []`.
        let tag102: [u8; 5] = [0xd8, 0x66, 0x82, 0x01, 0x80];
        let mut raw = vec![0x81u8]; // array(1)
        raw.extend_from_slice(&tag102);

        // Typed value the decoder produces from the tag-102 form.
        let datum = PrimPD::Constr(1, vec![]);

        let out = datums_to_plutus(std::slice::from_ref(&datum), Some(&raw)).unwrap();
        assert_eq!(out.len(), 1);

        let original_hash = blake2b_256(&tag102).0;
        let reencode_hash = blake2b_256(&[0xd8, 0x7a, 0x80]).0; // compact Constr 1 []
        assert_ne!(
            original_hash, reencode_hash,
            "test premise: the two encodings must hash differently"
        );
        assert_eq!(
            out[0].0, original_hash,
            "txInfoData must key on the original tag-102 bytes"
        );
        assert_ne!(
            out[0].0, reencode_hash,
            "txInfoData must NOT re-encode the datum before hashing"
        );

        // With no original bytes available, fall back to the canonical re-encode.
        let fb = datums_to_plutus(std::slice::from_ref(&datum), None).unwrap();
        assert_eq!(
            fb[0].0, reencode_hash,
            "fallback path hashes the canonical re-encode"
        );
    }

    /// Encode a reward address as the 29-byte blob `Withdrawal.reward_account`
    /// expects: `header_byte | hash28`. Header bit 4 = is-script, bits 0-3 =
    /// network. Bits 5-7 are `0b111` for reward addresses.
    fn encode_reward_addr_blob(mainnet: bool, is_script: bool, hash: [u8; 28]) -> Vec<u8> {
        // Reward addresses use the high nibble `0b1110` (key) or `0b1111`
        // (script), with the low nibble holding the network id.
        let net = if mainnet { 0x01u8 } else { 0x00u8 };
        let header = if is_script { 0xf0 } else { 0xe0 } | net;
        let mut v = Vec::with_capacity(29);
        v.push(header);
        v.extend_from_slice(&hash);
        v
    }

    fn h28(b: u8) -> dugite_primitives::hash::Hash28 {
        Hash::<28>([b; 28])
    }

    fn h32(b: u8) -> dugite_primitives::hash::Hash<32> {
        Hash::<32>([b; 32])
    }

    fn key_cred(b: u8) -> PrimCred {
        PrimCred::VerificationKey(h28(b))
    }

    fn script_cred(b: u8) -> PrimCred {
        PrimCred::Script(h28(b))
    }

    // ────────────────────────────────────────────────────────────
    // credential / address translation
    // ────────────────────────────────────────────────────────────

    #[test]
    fn credential_to_plutus_round_trips_pubkey() {
        let pl = credential_to_plutus(&key_cred(0x11));
        assert!(matches!(pl, PlCredential::PubKey(h) if h == [0x11u8; 28]));
    }

    #[test]
    fn credential_to_plutus_round_trips_script() {
        let pl = credential_to_plutus(&script_cred(0x22));
        assert!(matches!(pl, PlCredential::Script(h) if h == [0x22u8; 28]));
    }

    #[test]
    fn address_to_plutus_base_includes_staking_hash() {
        let addr = PrimAddress::Base(BaseAddress {
            network: NetworkId::Mainnet,
            payment: key_cred(1),
            stake: key_cred(2),
        });
        let pl = address_to_plutus(&addr).unwrap();
        assert!(matches!(pl.payment, PlCredential::PubKey(h) if h == [1u8; 28]));
        assert!(matches!(
            pl.staking,
            Some(StakingCredential::Hash(PlCredential::PubKey(h))) if h == [2u8; 28]
        ));
    }

    #[test]
    fn address_to_plutus_enterprise_has_no_staking() {
        let addr = PrimAddress::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: script_cred(3),
        });
        let pl = address_to_plutus(&addr).unwrap();
        assert!(matches!(pl.payment, PlCredential::Script(h) if h == [3u8; 28]));
        assert!(pl.staking.is_none());
    }

    #[test]
    fn address_to_plutus_pointer_carries_triple() {
        let addr = PrimAddress::Pointer(PointerAddress {
            network: NetworkId::Mainnet,
            payment: key_cred(4),
            pointer: PrimPointer {
                slot: 100,
                tx_index: 5,
                cert_index: 1,
            },
        });
        let pl = address_to_plutus(&addr).unwrap();
        assert!(matches!(
            pl.staking,
            Some(StakingCredential::Pointer {
                slot: 100,
                tx: 5,
                cert: 1
            })
        ));
    }

    #[test]
    fn address_to_plutus_rejects_reward_address() {
        let addr = PrimAddress::Reward(RewardAddress {
            network: NetworkId::Mainnet,
            stake: key_cred(9),
        });
        let err = address_to_plutus(&addr).unwrap_err();
        assert!(matches!(err, PhaseTwoError::Internal(_)));
    }

    #[test]
    fn address_to_plutus_rejects_byron() {
        let addr = PrimAddress::Byron(dugite_primitives::address::ByronAddress { payload: vec![] });
        let err = address_to_plutus(&addr).unwrap_err();
        assert!(matches!(err, PhaseTwoError::Internal(_)));
    }

    // ────────────────────────────────────────────────────────────
    // value / mint
    // ────────────────────────────────────────────────────────────

    #[test]
    fn value_to_plutus_emits_ada_entry_first() {
        let v = PrimValue::lovelace(1_000_000);
        let pl = value_to_plutus(&v);
        assert_eq!(pl.policies.len(), 1);
        assert_eq!(pl.policies[0].0, [0u8; 28]);
        assert_eq!(pl.policies[0].1.len(), 1);
        assert_eq!(pl.policies[0].1[0].0, Vec::<u8>::new());
        assert_eq!(pl.policies[0].1[0].1, BigInt::from(1_000_000));
    }

    #[test]
    fn value_to_plutus_emits_multi_asset_after_ada() {
        let mut assets = BTreeMap::new();
        let name = AssetName::new(b"TOKEN".to_vec()).unwrap();
        assets.insert(name.clone(), 42u64);
        let mut ma = BTreeMap::new();
        ma.insert(h28(0xaa), assets);
        let v = PrimValue {
            coin: Lovelace(500),
            multi_asset: ma,
        };
        let pl = value_to_plutus(&v);
        assert_eq!(pl.policies.len(), 2);
        // ADA first.
        assert_eq!(pl.policies[0].0, [0u8; 28]);
        // Then the policy.
        assert_eq!(pl.policies[1].0, [0xaa; 28]);
        assert_eq!(pl.policies[1].1[0].0, b"TOKEN".to_vec());
        assert_eq!(pl.policies[1].1[0].1, BigInt::from(42));
    }

    #[test]
    fn mint_to_plutus_omits_ada_entry_and_keeps_signs() {
        let mut assets = BTreeMap::new();
        assets.insert(AssetName::new(b"BURN".to_vec()).unwrap(), -1_000i64);
        assets.insert(AssetName::new(b"MINT".to_vec()).unwrap(), 1_000i64);
        let mut mint = BTreeMap::new();
        mint.insert(h28(0xbb), assets);
        let pl = mint_to_plutus(&mint);
        assert_eq!(pl.policies.len(), 1);
        assert_eq!(pl.policies[0].0, [0xbb; 28]);
        // BTreeMap orders BURN < MINT lexicographically.
        assert_eq!(pl.policies[0].1[0].0, b"BURN".to_vec());
        assert_eq!(pl.policies[0].1[0].1, BigInt::from(-1_000));
        assert_eq!(pl.policies[0].1[1].0, b"MINT".to_vec());
        assert_eq!(pl.policies[0].1[1].1, BigInt::from(1_000));
    }

    // ────────────────────────────────────────────────────────────
    // withdrawals
    // ────────────────────────────────────────────────────────────

    #[test]
    fn withdrawal_to_plutus_unwraps_key_stake_credential() {
        let blob = encode_reward_addr_blob(true, false, [7u8; 28]);
        let w = Withdrawal {
            reward_account: blob,
            amount: Lovelace(123_456),
        };
        let (sc, amt) = withdrawal_to_plutus(&w).unwrap();
        assert!(matches!(
            sc,
            StakingCredential::Hash(PlCredential::PubKey(h)) if h == [7u8; 28]
        ));
        assert_eq!(amt, BigInt::from(123_456));
    }

    #[test]
    fn withdrawal_to_plutus_unwraps_script_stake_credential() {
        let blob = encode_reward_addr_blob(false, true, [0x55u8; 28]);
        let w = Withdrawal {
            reward_account: blob,
            amount: Lovelace(1),
        };
        let (sc, _) = withdrawal_to_plutus(&w).unwrap();
        assert!(matches!(
            sc,
            StakingCredential::Hash(PlCredential::Script(h)) if h == [0x55u8; 28]
        ));
    }

    #[test]
    fn withdrawal_to_plutus_rejects_non_reward_address() {
        // Enterprise address blob (header 0x60) is not a reward address.
        let mut blob = vec![0x60u8];
        blob.extend([1u8; 28]);
        let w = Withdrawal {
            reward_account: blob,
            amount: Lovelace(1),
        };
        let err = withdrawal_to_plutus(&w).unwrap_err();
        assert!(matches!(err, PhaseTwoError::Internal(_)));
    }

    #[test]
    fn withdrawal_to_plutus_rejects_malformed_blob() {
        let w = Withdrawal {
            reward_account: vec![],
            amount: Lovelace(1),
        };
        let err = withdrawal_to_plutus(&w).unwrap_err();
        assert!(matches!(err, PhaseTwoError::Internal(_)));
    }

    /// The LEDGER withdrawal helper [`ledger_ordered_withdrawals`] — which
    /// feeds the V3 `txInfoWdrl` builder AND the `Rewarding` redeemer index
    /// space — must list the SCRIPT-stake reward account BEFORE the KEY-stake
    /// account, matching the ledger `Map RewardAccount Coin` Ord
    /// (`(Network, Credential Script<Key, hash)`). The raw 29-byte
    /// reward-account blob order does the OPPOSITE (header high-nibble
    /// `0xE_`=key < `0xF_`=script ⇒ Key < Script), so this test pins that the
    /// `BTreeMap`-blob order is re-sorted to ledger order. (The V1/V2
    /// `withdrawals_to_plutus` builder does the REVERSE — Plutus Key < Script
    /// — see `withdrawals_to_plutus_v1v2_puts_key_before_script_contrast_v3`.)
    ///
    /// The key account is given a LOWER 28-byte hash than the script account so
    /// that BOTH the header nibble AND the hash bytes would place the key
    /// account first under blob order — only the ledger Script<Key rule flips
    /// it. This exercises the genuine inversion, not just a hash tie-break.
    #[test]
    fn ledger_ordered_withdrawals_puts_script_before_key() {
        let same_net = true;
        let key_blob = encode_reward_addr_blob(same_net, false, [0x01u8; 28]);
        let script_blob = encode_reward_addr_blob(same_net, true, [0x02u8; 28]);

        let mut wdrl: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        wdrl.insert(key_blob.clone(), Lovelace(10));
        wdrl.insert(script_blob.clone(), Lovelace(20));

        // Sanity: BTreeMap blob order is Key (0xE1..) BEFORE Script (0xF1..).
        let blob_first = wdrl.keys().next().unwrap();
        assert_eq!(blob_first, &key_blob, "blob order must be Key < Script");

        // Ledger order flips it: Script credential first.
        let ordered = ledger_ordered_withdrawals(&wdrl).unwrap();
        assert!(
            matches!(ordered[0].0, PrimCred::Script(h) if h.0 == [0x02u8; 28]),
            "ledger order must put the SCRIPT account first, got {:?}",
            ordered[0].0
        );
        assert!(
            matches!(ordered[1].0, PrimCred::VerificationKey(h) if h.0 == [0x01u8; 28]),
            "ledger order must put the KEY account second, got {:?}",
            ordered[1].0
        );
        assert_eq!(ordered[0].1, Lovelace(20));
        assert_eq!(ordered[1].1, Lovelace(10));
    }

    /// Contrast test: the SAME mixed key+script withdrawal set yields
    /// **KEY-first** via [`withdrawals_to_plutus`] (the V1/V2 `txInfoWdrl`
    /// builder — Plutus `Credential` Ord, Key < Script) but **SCRIPT-first**
    /// via [`ledger_ordered_withdrawals`] (the V3 `txInfoWdrl` builder + the
    /// `Rewarding` redeemer-pointer index — ledger `Credential` Ord,
    /// Script < Key). These two orders are GENUINELY OPPOSITE.
    ///
    /// Source: V1/V2 `Alonzo.transWithdrawals` folds into a fresh
    /// `Map StakingCredential Integer` and `Map.toList`s it (re-sorts by the
    /// Plutus Credential Ord = Key < Script); Babbage reuses it for both V1
    /// and V2. V3 `Conway.transTxBodyWithdrawals` preserves the ledger
    /// `Map RewardAccount Coin` order (Script < Key) via `unsafeFromList`.
    ///
    /// The key account is given a LOWER 28-byte hash than the script account
    /// so that the hash byte-order alone would place the key account first —
    /// only the credential-TYPE rule decides the flip, exercising the genuine
    /// inversion rather than a hash tie-break.
    #[test]
    fn withdrawals_to_plutus_v1v2_puts_key_before_script_contrast_v3() {
        let same_net = true;
        let key_blob = encode_reward_addr_blob(same_net, false, [0x01u8; 28]);
        let script_blob = encode_reward_addr_blob(same_net, true, [0x02u8; 28]);

        let mut wdrl: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        wdrl.insert(key_blob, Lovelace(10));
        wdrl.insert(script_blob, Lovelace(20));

        // V1/V2 builder: Plutus Credential Ord (Key < Script) ⇒ KEY first.
        let pl = withdrawals_to_plutus(&wdrl).unwrap();
        assert!(
            matches!(
                pl[0].0,
                StakingCredential::Hash(PlCredential::PubKey(h)) if h == [0x01u8; 28]
            ),
            "V1/V2 txInfoWdrl[0] must be the KEY account (Plutus Key < Script), got {:?}",
            pl[0].0
        );
        assert_eq!(pl[0].1, BigInt::from(10));
        assert!(
            matches!(
                pl[1].0,
                StakingCredential::Hash(PlCredential::Script(h)) if h == [0x02u8; 28]
            ),
            "V1/V2 txInfoWdrl[1] must be the SCRIPT account, got {:?}",
            pl[1].0
        );
        assert_eq!(pl[1].1, BigInt::from(20));

        // V3 builder / ledger order: Script < Key ⇒ SCRIPT first — OPPOSITE.
        let ordered = ledger_ordered_withdrawals(&wdrl).unwrap();
        assert!(
            matches!(ordered[0].0, PrimCred::Script(h) if h.0 == [0x02u8; 28]),
            "V3/ledger order must put the SCRIPT account first, got {:?}",
            ordered[0].0
        );
        assert!(
            matches!(ordered[1].0, PrimCred::VerificationKey(h) if h.0 == [0x01u8; 28]),
            "V3/ledger order must put the KEY account second, got {:?}",
            ordered[1].0
        );

        // And the two builders genuinely disagree on entry 0's credential type.
        let v1v2_first_is_key = matches!(pl[0].0, StakingCredential::Hash(PlCredential::PubKey(_)));
        let v3_first_is_script = matches!(ordered[0].0, PrimCred::Script(_));
        assert!(
            v1v2_first_is_key && v3_first_is_script,
            "V1/V2 (Key-first) and V3 (Script-first) withdrawal orders must be opposite"
        );
    }

    /// #844: two DISTINCT raw reward-account blobs that differ only in
    /// network id decode to the SAME `StakingCredential` (the derived
    /// `stake` drops the network component). `withdrawals_to_plutus` must
    /// fold them into ONE `txInfoWdrl` entry (last-wins over the raw
    /// ascending-byte-key order), matching a genuine
    /// `Map StakingCredential Integer`, not emit two separate entries for
    /// what Haskell represents as a single map key.
    #[test]
    fn withdrawals_to_plutus_dedups_same_credential_different_network() {
        let hash = [0x03u8; 28];
        // mainnet=false sorts before mainnet=true at the same header
        // high-nibble (network id is the low nibble), so the raw blob
        // ordering is: testnet_blob < mainnet_blob.
        let testnet_blob = encode_reward_addr_blob(false, false, hash);
        let mainnet_blob = encode_reward_addr_blob(true, false, hash);
        assert!(
            testnet_blob < mainnet_blob,
            "test setup: testnet blob must sort before mainnet blob"
        );

        let mut wdrl: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        wdrl.insert(testnet_blob, Lovelace(10));
        wdrl.insert(mainnet_blob, Lovelace(20));

        let pl = withdrawals_to_plutus(&wdrl).unwrap();
        assert_eq!(
            pl.len(),
            1,
            "same-credential entries (differing only by network) must fold into one, got {pl:?}"
        );
        assert!(matches!(
            pl[0].0,
            StakingCredential::Hash(PlCredential::PubKey(h)) if h == hash
        ));
        // Last-wins in ascending raw-key order: mainnet_blob (the larger
        // key) is inserted last, so its amount (20) must win over the
        // testnet entry's (10).
        assert_eq!(pl[0].1, BigInt::from(20));
    }

    /// The `Rewarding` redeemer-pointer index resolves over the SCRIPT-first
    /// LEDGER order (`ledger_ordered_withdrawals`), independent of Plutus
    /// language version — matching `redeemerPointerInverse` / `Set.elemAt`.
    /// For the mixed set above, ledger index 0 is the SCRIPT account.
    #[test]
    fn reward_redeemer_index_resolves_over_ledger_script_first_order() {
        let same_net = true;
        let key_blob = encode_reward_addr_blob(same_net, false, [0x01u8; 28]);
        let script_blob = encode_reward_addr_blob(same_net, true, [0x02u8; 28]);

        let mut wdrl: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        wdrl.insert(key_blob, Lovelace(10));
        wdrl.insert(script_blob, Lovelace(20));

        let ordered = ledger_ordered_withdrawals(&wdrl).unwrap();
        // Reward redeemer ptr `idx` indexes this ledger-ordered list: idx 0 is
        // the SCRIPT account, idx 1 the KEY account.
        assert!(
            matches!(ordered[0].0, PrimCred::Script(h) if h.0 == [0x02u8; 28]),
            "Rewarding redeemer index 0 must resolve to the SCRIPT account"
        );
        assert!(
            matches!(ordered[1].0, PrimCred::VerificationKey(h) if h.0 == [0x01u8; 28]),
            "Rewarding redeemer index 1 must resolve to the KEY account"
        );
    }

    // ────────────────────────────────────────────────────────────
    // slot ↔ posix time
    // ────────────────────────────────────────────────────────────

    fn preview_slot_config() -> SlotConfig {
        // Matches `dugite_ledger::plutus::SlotConfig::preview()` but
        // in dugite-uplc's field names.
        SlotConfig {
            network_start_unix_seconds: 1_666_656_000,
            slot_zero_offset: 0,
            slot_length_ms: 1_000,
            safe_zone_horizon_slot: None,
        }
    }

    #[test]
    fn slot_to_posix_ms_zero_slot_returns_network_start() {
        let sc = preview_slot_config();
        let ms = slot_to_posix_ms(0, &sc).unwrap();
        assert_eq!(ms, 1_666_656_000_000);
    }

    #[test]
    fn slot_to_posix_ms_advances_one_second_per_slot() {
        let sc = preview_slot_config();
        let ms_0 = slot_to_posix_ms(0, &sc).unwrap();
        let ms_60 = slot_to_posix_ms(60, &sc).unwrap();
        assert_eq!(ms_60 - ms_0, 60_000);
    }

    #[test]
    fn slot_to_posix_ms_byron_slots_use_20s_pivot() {
        // preprod: Shelley starts at absolute slot 86400 / unix 1655769600s;
        // Byron (slots < 86400) runs at 20s. cardano-ledger's multi-era
        // EpochInfo converts a Byron slot with Byron's 20s length — NOT the
        // Shelley 1s — and the previous code wrongly rejected slot<offset.
        let sc = SlotConfig {
            network_start_unix_seconds: 1_655_769_600,
            slot_zero_offset: 86_400,
            slot_length_ms: 1_000,
            safe_zone_horizon_slot: None,
        };
        // Byron slot 1000 → byron_start(1654041600000) + 1000*20000.
        assert_eq!(slot_to_posix_ms(1_000, &sc).unwrap(), 1_654_061_600_000);
        // Byron slot 39329 → 1654041600000 + 39329*20000.
        assert_eq!(slot_to_posix_ms(39_329, &sc).unwrap(), 1_654_828_180_000);
        // The pivot slot maps to exactly network_start (both era-lines meet).
        assert_eq!(slot_to_posix_ms(86_400, &sc).unwrap(), 1_655_769_600_000);
        // Shelley slot 100000 → network_start + (100000-86400)*1000.
        assert_eq!(slot_to_posix_ms(100_000, &sc).unwrap(), 1_655_783_200_000);
    }

    /// An interval may end at any `Word64` slot. Where the era has no end known, its time is as
    /// exact as any other (`slotToPOSIXTime`, cardano-ledger 12.0.1 `Alonzo/Plutus/TxInfo.hs`).
    #[test]
    fn the_last_slot_has_a_time_beyond_64_bits() {
        let sc = SlotConfig {
            network_start_unix_seconds: 1_506_203_091,
            slot_zero_offset: 0,
            slot_length_ms: 1_000,
            safe_zone_horizon_slot: None,
        };
        let range = valid_range_to_posix(None, Some(u64::MAX), &sc).unwrap();
        assert_eq!(range.upper, Some(18_446_744_075_215_754_706_000));
        let data = format!("{:?}", range.to_data(true));
        assert!(data.contains("18446744075215754706000"), "{data}");
    }

    #[test]
    fn valid_range_to_posix_open_on_both_ends() {
        let sc = preview_slot_config();
        let r = valid_range_to_posix(None, None, &sc).unwrap();
        assert_eq!(r.lower, None);
        assert_eq!(r.upper, None);
    }

    #[test]
    fn valid_range_to_posix_translates_bounds() {
        let sc = preview_slot_config();
        let r = valid_range_to_posix(Some(10), Some(20), &sc).unwrap();
        assert_eq!(r.lower, Some(slot_to_posix_ms(10, &sc).unwrap()));
        assert_eq!(r.upper, Some(slot_to_posix_ms(20, &sc).unwrap()));
        assert!(r.upper.unwrap() > r.lower.unwrap());
    }

    // ────────────────────────────────────────────────────────────
    // Safe-zone horizon enforcement (mirrors Haskell PastHorizon)
    // ────────────────────────────────────────────────────────────

    #[test]
    fn slot_to_posix_ms_rejects_at_horizon_boundary() {
        // Mirrors the exact predicate `slot < horizon`: the horizon itself
        // is the exclusive upper bound — `slot == horizon` is past horizon.
        let mut sc = preview_slot_config();
        sc.safe_zone_horizon_slot = Some(800);
        let err = slot_to_posix_ms(800, &sc).unwrap_err();
        match err {
            PhaseTwoError::TimeTranslationPastHorizon { slot, horizon } => {
                assert_eq!(slot, 800);
                assert_eq!(horizon, 800);
            }
            other => panic!("expected TimeTranslationPastHorizon, got {other:?}"),
        }
    }

    #[test]
    fn slot_to_posix_ms_rejects_past_horizon() {
        // The exact regression case from Round 1 evidence:
        // requested SlotNo 865, era end (horizon) at SlotNo 800.
        let mut sc = preview_slot_config();
        sc.safe_zone_horizon_slot = Some(800);
        let err = slot_to_posix_ms(865, &sc).unwrap_err();
        assert!(matches!(
            err,
            PhaseTwoError::TimeTranslationPastHorizon {
                slot: 865,
                horizon: 800,
            }
        ));
    }

    #[test]
    fn slot_to_posix_ms_accepts_slot_below_horizon() {
        let mut sc = preview_slot_config();
        sc.safe_zone_horizon_slot = Some(800);
        // 799 < 800 → translatable.
        assert!(slot_to_posix_ms(799, &sc).is_ok());
        // 0 < 800 → translatable (origin).
        assert!(slot_to_posix_ms(0, &sc).is_ok());
    }

    #[test]
    fn slot_to_posix_ms_unbounded_horizon_accepts_far_future() {
        // `safe_zone_horizon_slot: None` mirrors Haskell `EraUnbounded`
        // / `UnsafeIndefiniteSafeZone`. No upper bound is enforced — but
        // production callers MUST set it; only tests rely on this.
        let sc = preview_slot_config();
        assert!(sc.safe_zone_horizon_slot.is_none());
        // A "far future" slot well past any reasonable horizon but small
        // enough not to trigger the i128→i64 overflow guard in
        // slot_to_posix_ms — proves the horizon check is the gating
        // predicate, not numeric range.
        assert!(slot_to_posix_ms(1_000_000_000, &sc).is_ok());
    }

    #[test]
    fn valid_range_to_posix_propagates_horizon_error() {
        // Phase-2 `transValidityInterval` translates BOTH bounds; the
        // error from the upper bound must propagate unchanged.
        let mut sc = preview_slot_config();
        sc.safe_zone_horizon_slot = Some(800);
        // Lower 100 is fine, upper 865 is past horizon.
        let err = valid_range_to_posix(Some(100), Some(865), &sc).unwrap_err();
        assert!(matches!(
            err,
            PhaseTwoError::TimeTranslationPastHorizon {
                slot: 865,
                horizon: 800,
            }
        ));
        // Symmetric: a past-horizon LOWER bound also errors.
        let err = valid_range_to_posix(Some(900), Some(950), &sc).unwrap_err();
        assert!(matches!(
            err,
            PhaseTwoError::TimeTranslationPastHorizon { .. }
        ));
    }

    // ────────────────────────────────────────────────────────────
    // input / id helpers
    // ────────────────────────────────────────────────────────────

    #[test]
    fn input_to_outref_preserves_hash_and_index() {
        let i = TransactionInput {
            transaction_id: h32(0xcc),
            index: 7,
        };
        let r = input_to_outref(&i);
        assert_eq!(r.tx_id, [0xcc; 32]);
        assert_eq!(r.idx, 7);
    }

    #[test]
    fn required_signers_to_plutus_round_trips_byte_arrays() {
        let signers = vec![h28(1), h28(2), h28(3)];
        let pl = required_signers_to_plutus(&signers);
        assert_eq!(pl, vec![[1u8; 28], [2u8; 28], [3u8; 28]]);
    }

    #[test]
    fn required_signers_to_plutus_padded_sorts_and_dedups_like_set_tolist() {
        // Wire order is non-canonical: out of ascending order AND with a
        // duplicate. Haskell `txInfoSignatories = Set.toList (Set KeyHash)`
        // yields ascending 28-byte order with duplicates removed, so the
        // padded builder must reproduce that regardless of wire order.
        let signers = vec![h32(3), h32(1), h32(2), h32(1)];
        let pl = required_signers_to_plutus_padded(&signers);
        assert_eq!(pl, vec![[1u8; 28], [2u8; 28], [3u8; 28]]);

        // Already-canonical input is unchanged (honest cardano-cli txs).
        let canonical = vec![h32(1), h32(2), h32(3)];
        assert_eq!(
            required_signers_to_plutus_padded(&canonical),
            vec![[1u8; 28], [2u8; 28], [3u8; 28]]
        );

        // Empty / single are trivially canonical.
        assert!(required_signers_to_plutus_padded(&[]).is_empty());
        assert_eq!(
            required_signers_to_plutus_padded(&[h32(7)]),
            vec![[7u8; 28]]
        );
    }

    // ────────────────────────────────────────────────────────────
    // PlutusData translation
    // ────────────────────────────────────────────────────────────

    #[test]
    fn plutus_data_to_data_translates_primitive_leaves() {
        let i = PrimPlutusData::Integer(BigInt::from(-42));
        assert_eq!(plutus_data_to_data(&i), Data::I((-42).into()));

        let b = PrimPlutusData::Bytes(b"hello".to_vec());
        assert_eq!(plutus_data_to_data(&b), Data::B(b"hello".to_vec().into()));
    }

    #[test]
    fn plutus_data_to_data_round_trips_constr_with_nested_fields() {
        let p = PrimPlutusData::Constr(
            3,
            vec![
                PrimPlutusData::Integer(BigInt::from(1)),
                PrimPlutusData::Bytes(vec![0xff, 0xee]),
                PrimPlutusData::List(vec![PrimPlutusData::Integer(BigInt::from(2))]),
            ],
        );
        let d = plutus_data_to_data(&p);
        assert_eq!(
            d,
            Data::constr(
                3,
                vec![
                    Data::I(1.into()),
                    Data::B(vec![0xff, 0xee].into()),
                    Data::List(vec![Data::I(2.into())].into()),
                ]
            )
        );
    }

    #[test]
    fn plutus_data_to_data_preserves_map_order() {
        let p = PrimPlutusData::Map(vec![
            (
                PrimPlutusData::Integer(BigInt::from(2)),
                PrimPlutusData::Bytes(vec![0x02]),
            ),
            (
                PrimPlutusData::Integer(BigInt::from(1)),
                PrimPlutusData::Bytes(vec![0x01]),
            ),
        ]);
        let d = plutus_data_to_data(&p);
        match &d {
            Data::Map(entries) => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].0, Data::I(2.into())); // input order preserved
                assert_eq!(entries[1].0, Data::I(1.into()));
            }
            other => panic!("expected Map, got {other:?}"),
        }
    }

    // ────────────────────────────────────────────────────────────
    // OutputDatum / TransactionOutput translation
    // ────────────────────────────────────────────────────────────

    #[test]
    fn datums_to_plutus_sorts_by_datum_hash_ascending() {
        // cardano-ledger builds txInfoData from the witness `TxDats =
        // Map DataHash (Data era)`, so entries are ordered ascending by the
        // 32-byte datum hash regardless of witness-set wire order. Feed several
        // distinct datums and assert the output is hash-sorted.
        let data: Vec<PrimPlutusData> = (0..6)
            .map(|n| PrimPlutusData::Integer(BigInt::from(n * 7 + 1)))
            .collect();
        let out = datums_to_plutus(&data, None).unwrap();
        assert_eq!(out.len(), 6);
        for w in out.windows(2) {
            assert!(
                w[0].0 <= w[1].0,
                "datums must be sorted ascending by hash: {:?} !<= {:?}",
                w[0].0,
                w[1].0
            );
        }
        // Sanity: the set of hashes equals the per-datum hashes (no loss).
        use std::collections::BTreeSet;
        let got: BTreeSet<[u8; 32]> = out.iter().map(|(h, _)| *h).collect();
        let expect: BTreeSet<[u8; 32]> = data
            .iter()
            .map(|d| datum_hash(&plutus_data_to_data(d)).unwrap())
            .collect();
        assert_eq!(got, expect);
    }

    #[test]
    fn output_datum_to_plutus_covers_all_three_variants() {
        assert_eq!(
            output_datum_to_plutus(&PrimOutputDatum::None),
            PlOutputDatum::None
        );
        let hash = Hash::<32>([0xee; 32]);
        assert_eq!(
            output_datum_to_plutus(&PrimOutputDatum::DatumHash(hash)),
            PlOutputDatum::Hash([0xee; 32])
        );
        let inline = PrimOutputDatum::InlineDatum {
            data: PrimPlutusData::Integer(BigInt::from(7)),
            raw_cbor: None,
        };
        assert_eq!(
            output_datum_to_plutus(&inline),
            PlOutputDatum::Inline(Data::I(7.into()))
        );
    }

    fn enterprise_output(lovelace: u64) -> PrimTxOut {
        PrimTxOut {
            address: PrimAddress::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: key_cred(0x77),
            }),
            value: PrimValue::lovelace(lovelace),
            datum: PrimOutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    #[test]
    fn output_to_plutus_translates_address_value_datum() {
        let out = enterprise_output(2_500_000);
        let pl = output_to_plutus(&out).unwrap();
        assert!(matches!(pl.address.payment, PlCredential::PubKey(h) if h == [0x77; 28]));
        assert!(pl.address.staking.is_none());
        assert_eq!(pl.value.policies[0].1[0].1, BigInt::from(2_500_000));
        assert_eq!(pl.datum, PlOutputDatum::None);
        // No script_ref → no reference_script.
        assert!(pl.reference_script.is_none());
    }

    // ────────────────────────────────────────────────────────────
    // script-ref hashing
    // ────────────────────────────────────────────────────────────

    #[test]
    fn script_ref_hash_plutus_v1_v2_v3_use_distinct_tag_bytes() {
        // Same raw script bytes through three Plutus versions must yield
        // three different hashes — proving the tag byte participates.
        let bytes = vec![0xab, 0xcd, 0xef];
        let h1 = script_ref_hash(&PrimScriptRef::PlutusV1(bytes.clone()));
        let h2 = script_ref_hash(&PrimScriptRef::PlutusV2(bytes.clone()));
        let h3 = script_ref_hash(&PrimScriptRef::PlutusV3(bytes.clone()));
        assert_ne!(h1, h2);
        assert_ne!(h2, h3);
        assert_ne!(h1, h3);
    }

    #[test]
    fn script_ref_hash_plutus_v1_matches_manual_blake2b_224() {
        // Cross-check against the same `blake2b_224(tag || raw)` formula used
        // by the existing `dugite-cli policyid` path.
        let raw = vec![0x12, 0x34, 0x56];
        let expected = {
            let mut buf = vec![0x01];
            buf.extend_from_slice(&raw);
            dugite_primitives::hash::blake2b_224(&buf).0
        };
        assert_eq!(script_ref_hash(&PrimScriptRef::PlutusV1(raw)), expected);
    }

    #[test]
    fn script_ref_hash_native_uses_cbor_preimage_and_tag_zero() {
        // A NativeScript hash should equal blake2b_224(0x00 || cbor(script)).
        // We don't pin a specific byte value here (the encoder owns that),
        // but we verify the contract: independent encode + manual hash
        // yields the same digest the helper produced.
        let script = dugite_primitives::transaction::NativeScript::InvalidBefore(
            dugite_primitives::time::SlotNo(123),
        );
        let helper = script_ref_hash(&PrimScriptRef::native(script.clone()));
        let manual = {
            let cbor = dugite_serialization::encode::encode_native_script(&script);
            let mut buf = vec![0x00];
            buf.extend_from_slice(&cbor);
            dugite_primitives::hash::blake2b_224(&buf).0
        };
        assert_eq!(helper, manual);
    }

    /// A native script with original bytes hashes over them, not a re-encode.
    #[test]
    fn script_ref_hash_native_uses_its_original_bytes() {
        // `RequireTimeStart 123` as an indefinite-length array.
        let original = vec![0x9f, 0x04, 0x18, 0x7b, 0xff];
        let script = dugite_primitives::transaction::NativeScript::InvalidBefore(
            dugite_primitives::time::SlotNo(123),
        );
        let with_bytes = script_ref_hash(&PrimScriptRef::NativeScript {
            script: script.clone(),
            raw_cbor: Some(original.clone()),
        });
        let mut preimage = vec![0x00];
        preimage.extend_from_slice(&original);
        assert_eq!(
            with_bytes,
            dugite_primitives::hash::blake2b_224(&preimage).0
        );
        assert_ne!(with_bytes, script_ref_hash(&PrimScriptRef::native(script)));
    }

    #[test]
    fn script_ref_hash_native_differs_from_plutus_with_same_cbor() {
        // Same raw bytes used as plutus and as native preimage must hash
        // differently because the tag byte is different.
        let raw = vec![0x01, 0x02, 0x03];
        let plutus_h = script_ref_hash(&PrimScriptRef::PlutusV1(raw.clone()));
        let manual_native = {
            let mut buf = vec![0x00];
            buf.extend_from_slice(&raw);
            dugite_primitives::hash::blake2b_224(&buf).0
        };
        assert_ne!(plutus_h, manual_native);
    }

    #[test]
    fn output_to_plutus_populates_reference_script_when_present() {
        let mut out = enterprise_output(1);
        let raw = vec![0xff; 8];
        out.script_ref = Some(PrimScriptRef::PlutusV3(raw.clone()));
        let pl = output_to_plutus(&out).unwrap();
        assert_eq!(
            pl.reference_script,
            Some(script_ref_hash(&PrimScriptRef::PlutusV3(raw)))
        );
    }

    #[test]
    fn output_to_plutus_propagates_address_failure() {
        // Byron output triggers `address_to_plutus`'s `Internal` error.
        let out = PrimTxOut {
            address: PrimAddress::Byron(dugite_primitives::address::ByronAddress {
                payload: vec![],
            }),
            value: PrimValue::lovelace(1),
            datum: PrimOutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let err = output_to_plutus(&out).unwrap_err();
        assert!(matches!(err, PhaseTwoError::Internal(_)));
    }

    // ────────────────────────────────────────────────────────────
    // input → TxInInfo resolution
    // ────────────────────────────────────────────────────────────

    fn resolved_entry(hash_byte: u8, idx: u32, lovelace: u64) -> (PrimTxIn, PrimTxOut, Vec<u8>) {
        (
            PrimTxIn {
                transaction_id: h32(hash_byte),
                index: idx,
            },
            enterprise_output(lovelace),
            vec![0x00],
        )
    }

    #[test]
    fn input_to_txininfo_finds_matching_resolved_entry() {
        let resolved = vec![
            resolved_entry(0xaa, 0, 1_000_000),
            resolved_entry(0xbb, 1, 2_000_000),
        ];
        let input = PrimTxIn {
            transaction_id: h32(0xbb),
            index: 1,
        };
        let info = input_to_txininfo(&input, &resolved).unwrap();
        assert_eq!(info.out_ref.tx_id, [0xbb; 32]);
        assert_eq!(info.out_ref.idx, 1);
        assert_eq!(
            info.resolved.value.policies[0].1[0].1,
            BigInt::from(2_000_000)
        );
    }

    /// #844: `inputs_to_txininfos` now resolves each input via a
    /// pre-built index (`index_resolved`) instead of `input_to_txininfo`'s
    /// linear scan, to avoid O(inputs · resolved) rescanning on a
    /// Plutus-dense many-input tx. Pin that the index preserves the
    /// linear scan's FIRST-occurrence-wins semantics for the
    /// (should-never-happen) case of a duplicate `PrimTxIn` in
    /// `resolved` — a plain `HashMap::collect()` would be last-wins and
    /// silently diverge from `input_to_txininfo`'s behavior.
    #[test]
    fn inputs_to_txininfos_first_occurrence_wins_on_duplicate_resolved_entry() {
        let resolved = vec![
            resolved_entry(0xaa, 0, 1_000_000),
            resolved_entry(0xaa, 0, 9_999_999), // duplicate PrimTxIn key
        ];
        let inputs = vec![PrimTxIn {
            transaction_id: h32(0xaa),
            index: 0,
        }];
        let via_index = inputs_to_txininfos(&inputs, &resolved).unwrap();
        let via_linear_scan = input_to_txininfo(&inputs[0], &resolved).unwrap();
        assert_eq!(
            via_index[0].resolved.value.policies[0].1[0].1,
            BigInt::from(1_000_000),
            "indexed path must return the FIRST matching resolved entry"
        );
        assert_eq!(
            via_index[0].resolved.value.policies[0].1[0].1,
            via_linear_scan.resolved.value.policies[0].1[0].1,
            "indexed and linear-scan resolution must agree"
        );
    }

    #[test]
    fn input_to_txininfo_errors_when_input_not_in_resolved() {
        let resolved = vec![resolved_entry(0xaa, 0, 1)];
        let missing = PrimTxIn {
            transaction_id: h32(0xff),
            index: 9,
        };
        let err = input_to_txininfo(&missing, &resolved).unwrap_err();
        let PhaseTwoError::UtxoDecode(msg) = err else {
            panic!("expected UtxoDecode");
        };
        assert!(msg.contains("not in resolved-utxo map"), "got: {msg}");
        // The error should also surface the missing tx/idx for diagnosis.
        assert!(msg.contains("@9"), "got: {msg}");
    }

    /// Verifies that `inputs_to_txininfos` preserves the order of the slice it
    /// receives. Callers (populate_tx_info_v1/v2/v3) must sort the slice first
    /// via [`sort_inputs`]; this test confirms the function itself is pass-through.
    #[test]
    fn inputs_to_txininfos_preserves_caller_order() {
        let resolved = vec![
            resolved_entry(0xaa, 0, 1),
            resolved_entry(0xbb, 0, 2),
            resolved_entry(0xcc, 0, 3),
        ];
        // Caller-supplied order (unsorted): cc, aa, bb.
        let inputs = vec![
            PrimTxIn {
                transaction_id: h32(0xcc),
                index: 0,
            },
            PrimTxIn {
                transaction_id: h32(0xaa),
                index: 0,
            },
            PrimTxIn {
                transaction_id: h32(0xbb),
                index: 0,
            },
        ];
        let infos = inputs_to_txininfos(&inputs, &resolved).unwrap();
        let coins: Vec<u64> = infos
            .iter()
            .map(|i| match &i.resolved.value.policies[0].1[0].1 {
                v if v == &BigInt::from(1) => 1u64,
                v if v == &BigInt::from(2) => 2u64,
                v if v == &BigInt::from(3) => 3u64,
                _ => unreachable!(),
            })
            .collect();
        // cc=3, aa=1, bb=2 — caller order preserved.
        assert_eq!(coins, vec![3, 1, 2]);
    }

    /// Regression test for the Alonzo spend-redeemer sort-order bug.
    ///
    /// `sort_inputs` must return inputs in ascending `Ord TxIn` order:
    /// (TxId raw bytes lex, then TxIx numeric). This matches Haskell's
    /// `Set TxIn` which is what `txInfoInputs` / redeemer index resolution use.
    ///
    /// Vector mirrors the confirmed mainnet tx ground-truth:
    ///  wire[0]=0xfb#0, wire[1]=0xf9#1  →  sorted[0]=0xf9#1, sorted[1]=0xfb#0
    /// (since 0xf9 < 0xfb byte-lexicographically).
    #[test]
    fn sort_inputs_orders_by_txid_bytes_then_index() {
        // input_a: 0xfb…#0 — wire-first, but sorted-SECOND (0xfb > 0xf9).
        let input_a = PrimTxIn {
            transaction_id: h32(0xfb),
            index: 0,
        };
        // input_b: 0xf9…#1 — wire-second, but sorted-FIRST (0xf9 < 0xfb).
        let input_b = PrimTxIn {
            transaction_id: h32(0xf9),
            index: 1,
        };
        // Wire order: [input_a, input_b].
        let wire = vec![input_a.clone(), input_b.clone()];
        let sorted = sort_inputs(&wire);

        // sorted[0] must be the 0xf9 entry (smaller TxId), sorted[1] the 0xfb entry.
        assert_eq!(
            sorted[0].transaction_id.0, [0xf9u8; 32],
            "sorted[0] must be 0xf9 (smaller TxId)"
        );
        assert_eq!(sorted[0].index, 1);
        assert_eq!(
            sorted[1].transaction_id.0, [0xfbu8; 32],
            "sorted[1] must be 0xfb (larger TxId)"
        );
        assert_eq!(sorted[1].index, 0);

        // Redeemer Spend index=1 must now resolve to sorted[1]=0xfb#0, not wire[1]=0xf9#1.
        // (The full end-to-end is pinned in redeemer_resolve::tests::
        //  spend_redeemer_index_uses_sorted_input_set_not_wire_order.)
    }

    /// Same-TxId entries sort by index numerically (TxIx = Word16 numeric order).
    #[test]
    fn sort_inputs_same_txid_ordered_by_index() {
        let inputs = vec![
            PrimTxIn {
                transaction_id: h32(0xaa),
                index: 5,
            },
            PrimTxIn {
                transaction_id: h32(0xaa),
                index: 0,
            },
            PrimTxIn {
                transaction_id: h32(0xaa),
                index: 2,
            },
        ];
        let sorted = sort_inputs(&inputs);
        assert_eq!(sorted[0].index, 0);
        assert_eq!(sorted[1].index, 2);
        assert_eq!(sorted[2].index, 5);
    }

    #[test]
    fn sort_inputs_dedups_repeated_txin_like_a_set() {
        // cardano-ledger `inputsTxBodyL :: Set TxIn` dedups repeated wire TxIns.
        // The `Spending` redeemer pointer / `txInfoInputs` index into the
        // deduped set, so a repeated TxIn must collapse to one entry.
        let dup = PrimTxIn {
            transaction_id: h32(0xcc),
            index: 1,
        };
        let inputs = vec![
            PrimTxIn {
                transaction_id: h32(0xaa),
                index: 0,
            },
            dup.clone(),
            dup.clone(),
            PrimTxIn {
                transaction_id: h32(0xee),
                index: 0,
            },
        ];
        let sorted = sort_inputs(&inputs);
        assert_eq!(sorted.len(), 3, "duplicate TxIn must collapse to one");
        assert_eq!(sorted[0].transaction_id, h32(0xaa));
        assert_eq!(sorted[1].transaction_id, h32(0xcc));
        assert_eq!(sorted[2].transaction_id, h32(0xee));
    }

    #[test]
    fn inputs_to_txininfos_surfaces_first_missing_input() {
        let resolved = vec![resolved_entry(0xaa, 0, 1)];
        let inputs = vec![
            PrimTxIn {
                transaction_id: h32(0xaa),
                index: 0,
            },
            PrimTxIn {
                transaction_id: h32(0xbb),
                index: 0,
            },
        ];
        let err = inputs_to_txininfos(&inputs, &resolved).unwrap_err();
        let PhaseTwoError::UtxoDecode(msg) = err else {
            panic!("expected UtxoDecode");
        };
        assert!(msg.contains("@0"), "got: {msg}");
    }
}
