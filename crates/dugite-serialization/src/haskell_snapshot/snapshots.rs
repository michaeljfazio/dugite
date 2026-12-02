//! Decoder for the Haskell `SnapShots` snapshot format.
//!
//! The `SnapShots` value sits inside `EpochState` and carries the three
//! stake-distribution snapshots used by the Ouroboros reward calculation:
//!
//! ```text
//! SnapShots = array(4) [mark, set, go, fee: uint]
//! ```
//!
//! At cardano-node 11.2.x (cardano-ledger-core 1.22.0.0) the three snapshots are
//! wrapped: `mark = array(3)[SnapShot, msEpochNo, msLeiosCommitteeSize]`,
//! `set = array(2)[SnapShot, LeiosCommittee]`, `go = array(1)[SnapShot]`. Both the
//! bare (11.0.1 and earlier) and the wrapped slots are read; see [`decode_snapshots`].
//!
//! Each individual `SnapShot` is encoded in one of two formats depending on the
//! version of the Haskell node that produced the snapshot file:
//!
//! **Old format (array(3))** — current on preview at epoch 1259:
//! ```text
//! SnapShot = array(3) [
//!   stake:      map(credential → uint),       -- lovelace per staker
//!   delegs:     map(credential → bytes(28)),  -- staker → pool hash
//!   poolParams: map(bytes(28) → SnapShotPool) -- pool hash → pool data
//! ]
//! ```
//!
//! **New format (array(2))** — HEAD of cardano-ledger (not yet on testnet):
//! ```text
//! SnapShot = array(2) [
//!   stakeWithDelegation: map(credential → array(2)[coin, bytes(28)]),
//!   poolSnapshots:       map(bytes(28) → SnapShotPool)
//! ]
//! ```
//!
//! Both formats are handled by checking the outer array length.
//!
//! ## Pool snapshot layout (old and new)
//!
//! ```text
//! SnapShotPool = array(9 | 10) [
//!   [0] pool_id:        bytes(28)           -- pool key hash (same as map key, skip)
//!   [1] vrf_hash:       bytes(32)
//!   [2] pledge:         uint
//!   [3] cost:           uint
//!   [4] margin:         tag(30) [num, den]
//!   [5] reward_account: bytes(29)
//!   [6] owners:         tag(258)? array([bytes(28)])
//!   [7] relays:         array([relay])
//!   [8] metadata:       null | array(2)[url, hash32]
//!   [9] (optional)      extra field — skipped
//! ]
//! ```

use crate::error::SerializationError;
use crate::haskell_snapshot::cbor_utils::{
    decode_array_len, decode_bytes, decode_credential, decode_hash28, decode_hash32, decode_null,
    decode_rational, decode_text, decode_uint, expect_bls_key_nothing, skip_cbor_value, MapReader,
};
use crate::haskell_snapshot::types::{
    HaskellRelay, HaskellSnapShot, HaskellSnapShotPool, HaskellSnapShots,
};
use dugite_primitives::hash::{Hash28, Hash32};
use std::collections::HashMap;

/// Maximum number of pool owners we accept on snapshot decode (#554 cap).
/// Real pools have 1-3 owners; 1024 is far beyond any conceivable real value
/// and far below any allocation-bomb threshold.
const MAX_POOL_OWNERS: usize = 1024;

/// Maximum number of pool relays we accept on snapshot decode (#554 cap).
/// Real pools typically advertise 1-6 relays; 1024 is generous.
const MAX_POOL_RELAYS: usize = 1024;

/// Which of the three snapshot slots of `SnapShots` is being read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Mark,
    Set,
    Go,
}

impl Slot {
    fn name(self) -> &'static str {
        match self {
            Slot::Mark => "MarkSnapShot",
            Slot::Set => "SetSnapShot",
            Slot::Go => "GoSnapShot",
        }
    }

    /// The array length of the cardano-node 11.2.x wrapper of this slot.
    fn wrapper_len(self) -> usize {
        match self {
            Slot::Mark => 3,
            Slot::Set => 2,
            Slot::Go => 1,
        }
    }
}

/// Decode a complete `SnapShots = array(4) [mark, set, go, fee]`.
///
/// Two layouts, told apart per slot by the major type of the slot array's
/// first element:
///
/// * cardano-node 11.0.1 (and earlier): each slot is a bare `SnapShot`, whose
///   first element is a MAP.
/// * cardano-node 11.2.x (cardano-ledger-core 1.22.0.0, rev 95b369053fd3
///   `State/SnapShots.hs` L397-407, L439-447, L479-483, L543-550): each slot is
///   a wrapper whose first element is the `SnapShot`, an ARRAY:
///   `MarkSnapShot = array(3)[SnapShot, msEpochNo, msLeiosCommitteeSize::Word16]`,
///   `SetSnapShot  = array(2)[SnapShot, LeiosCommittee]`,
///   `GoSnapShot   = array(1)[SnapShot]`.
///   The mark epoch, the committee size and the committee are not carried by
///   dugite (the committee is empty and the size 0 before Dijkstra) and are
///   skipped after being checked for their shape.
///
/// Returns `(snapshots, bytes_consumed)`.
pub fn decode_snapshots(data: &[u8]) -> Result<(HaskellSnapShots, usize), SerializationError> {
    let mut off = 0;

    // Top-level array(4)
    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "SnapShots: expected array(4), got array({arr_len})"
        )));
    }

    // [0] mark
    let (mark, n) = decode_snapshot_slot(&data[off..], Slot::Mark)?;
    off += n;

    // [1] set
    let (set, n) = decode_snapshot_slot(&data[off..], Slot::Set)?;
    off += n;

    // [2] go
    let (go, n) = decode_snapshot_slot(&data[off..], Slot::Go)?;
    off += n;

    // [3] fee: uint (accumulated fees not yet included in rewards)
    let (fee, n) = decode_uint(&data[off..])?;
    off += n;

    Ok((HaskellSnapShots { mark, set, go, fee }, off))
}

/// Decode one slot of `SnapShots`: a bare `SnapShot` (11.0.1) or the 11.2.x
/// wrapper around one. See [`decode_snapshots`].
fn decode_snapshot_slot(
    data: &[u8],
    slot: Slot,
) -> Result<(HaskellSnapShot, usize), SerializationError> {
    // Peek: header, then the major type of the first element.
    let (arr_len, hdr) = decode_array_len(data)?;
    let first_major = data.get(hdr).map(|b| b >> 5).ok_or_else(|| {
        SerializationError::CborDecode(format!("{}: unexpected EOF", slot.name()))
    })?;
    if first_major == 5 {
        // 11.0.1: the slot IS the SnapShot.
        return decode_snapshot(data);
    }
    // 11.2.x: the slot is a wrapper, and its first element is the SnapShot.
    if arr_len != slot.wrapper_len() {
        return Err(SerializationError::CborDecode(format!(
            "{}: expected array({}), got array({arr_len})",
            slot.name(),
            slot.wrapper_len()
        )));
    }
    let mut off = hdr;
    let (snap, n) = decode_snapshot(&data[off..])?;
    off += n;
    match slot {
        Slot::Mark => {
            // msEpochNo, msLeiosCommitteeSize (Word16)
            let (_epoch, n) = decode_uint(&data[off..])?;
            off += n;
            let (size, n) = decode_uint(&data[off..])?;
            off += n;
            if size > u64::from(u16::MAX) {
                return Err(SerializationError::CborDecode(format!(
                    "MarkSnapShot: msLeiosCommitteeSize {size} does not fit a Word16"
                )));
            }
            // Dugite carries no Leios committee. Importing a state that has one
            // would silently drop it, so it is refused until Dijkstra is supported.
            if size != 0 {
                return Err(SerializationError::CborDecode(format!(
                    "MarkSnapShot: msLeiosCommitteeSize is {size}; a state with a Leios \
                     committee (Dijkstra) is not supported"
                )));
            }
        }
        Slot::Set => {
            // ssLeiosCommittee: empty before Dijkstra (`array(0)`, as a real
            // cardano-node 11.2.2 writes it). A non-empty one is refused, not dropped.
            let (len, n) = decode_array_len(&data[off..]).map_err(|e| {
                SerializationError::CborDecode(format!(
                    "SetSnapShot: ssLeiosCommittee is not the empty array: {e}"
                ))
            })?;
            if len != 0 {
                return Err(SerializationError::CborDecode(format!(
                    "SetSnapShot: ssLeiosCommittee has {len} element(s); a state with a Leios \
                     committee (Dijkstra) is not supported"
                )));
            }
            off += n;
        }
        Slot::Go => {}
    }
    Ok((snap, off))
}

/// Decode a single `SnapShot`, dispatching on old (array(3)) vs new (array(2)) format.
fn decode_snapshot(data: &[u8]) -> Result<(HaskellSnapShot, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    match arr_len {
        3 => decode_snapshot_old(data, &mut off, arr_len).map(|s| (s, off)),
        2 => decode_snapshot_new(data, &mut off, arr_len).map(|s| (s, off)),
        _ => Err(SerializationError::CborDecode(format!(
            "SnapShot: expected array(2) or array(3), got array({arr_len})"
        ))),
    }
}

/// Decode old-format `SnapShot = array(3) [stake_map, delegs_map, pool_params_map]`.
///
/// `off` is positioned immediately after the array header on entry and advanced
/// to the end of the snapshot on return.
fn decode_snapshot_old(
    data: &[u8],
    off: &mut usize,
    _len: usize,
) -> Result<HaskellSnapShot, SerializationError> {
    // [0] stake: map(credential → uint)
    let (mut reader, n) = MapReader::new(&data[*off..])?;
    *off += n;
    let mut stake: HashMap<(u8, Hash28), u64> = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[*off..])? {
        let (cred, n) = decode_credential(&data[*off..])?;
        *off += n;
        let (coin, n) = decode_uint(&data[*off..])?;
        *off += n;
        stake.insert(cred, coin);
    }
    *off += reader.finish(&data[*off..])?;

    // [1] delegations: map(credential → bytes(28))
    let (mut reader, n) = MapReader::new(&data[*off..])?;
    *off += n;
    let mut delegations: HashMap<(u8, Hash28), Hash28> = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[*off..])? {
        let (cred, n) = decode_credential(&data[*off..])?;
        *off += n;
        let (pool_hash, n) = decode_hash28(&data[*off..])?;
        *off += n;
        delegations.insert(cred, pool_hash);
    }
    *off += reader.finish(&data[*off..])?;

    // [2] poolParams: map(bytes(28) → SnapShotPool)
    let (mut reader, n) = MapReader::new(&data[*off..])?;
    *off += n;
    let mut pool_params: HashMap<Hash28, HaskellSnapShotPool> =
        HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[*off..])? {
        // Map key: bytes(28) pool hash
        let (pool_id, n) = decode_hash28(&data[*off..])?;
        *off += n;
        // Map value: SnapShotPool array
        let (pool, n) = decode_snapshot_pool(&data[*off..])?;
        *off += n;
        pool_params.insert(pool_id, pool);
    }
    *off += reader.finish(&data[*off..])?;

    Ok(HaskellSnapShot {
        stake,
        delegations,
        pool_params,
    })
}

/// Decode new-format `SnapShot = array(2) [active_stake_map, pool_snapshots_map]`.
///
/// The active stake map combines stake and delegations:
/// ```text
/// active_stake_map: map(credential → array(2)[coin: uint, pool: bytes(28)])
/// ```
///
/// `off` is positioned immediately after the array header on entry and advanced
/// to the end of the snapshot on return.
fn decode_snapshot_new(
    data: &[u8],
    off: &mut usize,
    _len: usize,
) -> Result<HaskellSnapShot, SerializationError> {
    // [0] stakeWithDelegation: map(credential → [coin, pool_hash])
    let (mut reader, n) = MapReader::new(&data[*off..])?;
    *off += n;
    let mut stake: HashMap<(u8, Hash28), u64> = HashMap::with_capacity(reader.size_hint());
    let mut delegations: HashMap<(u8, Hash28), Hash28> = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[*off..])? {
        let (cred, n) = decode_credential(&data[*off..])?;
        *off += n;

        // StakeWithDelegation = array(2) [coin: uint, pool: bytes(28)]
        let (inner_len, n) = decode_array_len(&data[*off..])?;
        *off += n;
        if inner_len != 2 {
            return Err(SerializationError::CborDecode(format!(
                "StakeWithDelegation: expected array(2), got array({inner_len})"
            )));
        }
        let (coin, n) = decode_uint(&data[*off..])?;
        *off += n;
        let (pool_hash, n) = decode_hash28(&data[*off..])?;
        *off += n;

        stake.insert(cred, coin);
        delegations.insert(cred, pool_hash);
    }
    *off += reader.finish(&data[*off..])?;

    // [1] poolSnapshots: map(bytes(28) → SnapShotPool)
    let (mut reader, n) = MapReader::new(&data[*off..])?;
    *off += n;
    let mut pool_params: HashMap<Hash28, HaskellSnapShotPool> =
        HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[*off..])? {
        let (pool_id, n) = decode_hash28(&data[*off..])?;
        *off += n;
        let (pool, n) = decode_snapshot_pool(&data[*off..])?;
        *off += n;
        pool_params.insert(pool_id, pool);
    }
    *off += reader.finish(&data[*off..])?;

    Ok(HaskellSnapShot {
        stake,
        delegations,
        pool_params,
    })
}

/// Decode the per-pool entry within `ssStakePoolsSnapShot`.
///
/// The Haskell wire format **changed between cardano-node 10.6.2 and 11.0.1**
/// (cardano-ledger commits `f914065`/`ef97b72`, 2026-02-18/2026-03-04).  We
/// disambiguate the two layouts by peeking at field [1]: in the legacy
/// `StakePoolParams` CBORGroup [1] is the VRF hash (`bytes(32)`, major 2); in
/// the new `StakePoolSnapShot` [1] is `spssStakeRatio` (`tag(30) array(2)`,
/// major 6).
///
/// ## Legacy `StakePoolParams` (cardano-node ≤ 10.6.2)
///
/// ```text
/// array(9 | 10) [
///   [0] pool_id:        bytes(28)       -- same as outer map key, skipped
///   [1] vrf_hash:       bytes(32)
///   [2] pledge:         uint
///   [3] cost:           uint
///   [4] margin:         tag(30)? [num, den]
///   [5] reward_account: bytes(29)
///   [6] owners:         tag(258)? array([bytes(28)])
///   [7] relays:         array([relay])
///   [8] metadata:       null | array(2)[url, hash32]
///   [9] (optional)      extra field — skipped
/// ]
/// ```
///
/// ## New `StakePoolSnapShot` (cardano-node ≥ 11.0.1)
///
/// ```text
/// array(10) [
///   [0] spssStake:                    uint
///   [1] spssStakeRatio:               tag(30) array(2)[int, int]
///   [2] spssSelfDelegatedOwners:      tag(258)? array([bytes(28)])
///   [3] spssSelfDelegatedOwnersStake: uint
///   [4] spssVrf:                      bytes(32)
///   [5] spssPledge:                   uint
///   [6] spssCost:                     uint
///   [7] spssMargin:                   tag(30) array(2)
///   [8] spssNumDelegators:            uint
///   [9] spssAccountId:                array(2)[uint(0|1), bytes(28)]
/// ]
/// ```
///
/// In the new layout, owners/relays/metadata are NOT carried in the snapshot
/// (they live in `PState.psStakePools`).  We return empty Vecs/None for those
/// fields — downstream stake math only uses vrf/pledge/cost/margin/reward.
/// `spssSelfDelegatedOwners` [2] and `spssNumDelegators` [8] ARE carried and
/// are decoded: they come from the pool's unfiltered delegator set and cannot
/// be recovered from the non-zero `ActiveStake` half.
///
/// cardano-ledger rev 95b369053fd3 (`State/SnapShots.hs` L280-294) encodes
/// `StakePoolSnapShot` as `encodeListLen 11` in the order stake, stakeRatio,
/// selfDelegatedOwners, selfDelegatedOwnersStake, vrf, blsKey, pledge, cost,
/// margin, numDelegators, accountId (cardano-node 11.2.x). The 10-field
/// cardano-node 11.0.1 form has no `blsKey`. Both are decoded, by array length.
///
/// Returns `(pool, bytes_consumed)`.
fn decode_snapshot_pool(data: &[u8]) -> Result<(HaskellSnapShotPool, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len < 9 {
        return Err(SerializationError::CborDecode(format!(
            "SnapShotPool: expected array(9+), got array({arr_len})"
        )));
    }

    // Skip field [0] in both layouts (legacy: pool_id bytes(28) duplicating
    // the map key; new: spssStake uint).
    let n = skip_cbor_value(&data[off..])?;
    off += n;

    // Disambiguate by major type of field [1]:
    //   bytes (major 2) → legacy StakePoolParams
    //   tag   (major 6) → new StakePoolSnapShot
    let next_major = data.get(off).map(|b| b >> 5).ok_or_else(|| {
        SerializationError::CborDecode("SnapShotPool: unexpected EOF at field [1]".into())
    })?;

    if next_major == 6 {
        decode_new_snapshot_pool(data, off, arr_len)
    } else {
        decode_legacy_snapshot_pool(data, off, arr_len)
    }
}

/// Legacy `StakePoolParams` CBORGroup layout (cardano-node ≤ 10.6.2).
fn decode_legacy_snapshot_pool(
    data: &[u8],
    mut off: usize,
    arr_len: usize,
) -> Result<(HaskellSnapShotPool, usize), SerializationError> {
    // [1] vrf_hash: bytes(32)
    let (vrf_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    // [2] pledge: uint
    let (pledge, n) = decode_uint(&data[off..])?;
    off += n;

    // [3] cost: uint
    let (cost, n) = decode_uint(&data[off..])?;
    off += n;

    // [4] margin: Rational — tag(30) [num, den] or plain [num, den]
    let ((margin_num, margin_den), n) = decode_rational(&data[off..])?;
    off += n;

    // [5] reward_account: bytes(29) — raw reward address bytes (network tag + hash)
    let (reward_bytes, n) = decode_bytes(&data[off..])?;
    off += n;
    let reward_account = reward_bytes.to_vec();

    // [6] owners: CBOR set tag(258)? array([bytes(28)])
    let n = skip_set_tag(&data[off..])?;
    off += n;
    let (owners_len, n) = decode_array_len(&data[off..])?;
    off += n;
    // #554: cap declared length to prevent allocation bomb via tampered
    // snapshot. Real pools have at most a few owners; 1024 is generous.
    let owners_cap = super::cbor_utils::bounded_alloc_capacity(
        owners_len,
        MAX_POOL_OWNERS,
        data.len().saturating_sub(off),
    )?;
    let mut owners = Vec::with_capacity(owners_cap);
    for _ in 0..owners_len {
        let (hash, n) = decode_hash28(&data[off..])?;
        off += n;
        owners.push(hash);
    }

    // [7] relays: array([relay])
    let (relays_len, n) = decode_array_len(&data[off..])?;
    off += n;
    // #554: same cap rationale as owners.
    let relays_cap = super::cbor_utils::bounded_alloc_capacity(
        relays_len,
        MAX_POOL_RELAYS,
        data.len().saturating_sub(off),
    )?;
    let mut relays = Vec::with_capacity(relays_cap);
    for _ in 0..relays_len {
        let (relay, n) = decode_relay(&data[off..])?;
        off += n;
        relays.push(relay);
    }

    // [8] metadata: null | array(2)[url, hash32]
    let (metadata, n) = decode_optional_pool_metadata(&data[off..])?;
    off += n;

    // [9+] any extra fields — skip for forward compatibility
    for _ in 9..arr_len {
        let n = skip_cbor_value(&data[off..])?;
        off += n;
    }

    Ok((
        HaskellSnapShotPool {
            vrf_hash,
            pledge,
            cost,
            margin_num,
            margin_den,
            reward_account,
            owners,
            relays,
            metadata,
            self_delegated_owners: Vec::new(),
            num_delegators: None,
        },
        off,
    ))
}

/// New `StakePoolSnapShot`: the 10-field cardano-node 11.0.1 layout, or the
/// 11-field cardano-node 11.2.x layout, which adds `spssBlsKey ::
/// StrictMaybe BlsKeyState` between `spssVrf` and `spssPledge`
/// (cardano-ledger-core 1.22.0.0; `State/SnapShots.hs` L280-294 at rev
/// 95b369053fd3). The array length picks the layout. The BLS key is not carried
/// by the ledger, so only `SNothing` is accepted; a registered key is refused.
fn decode_new_snapshot_pool(
    data: &[u8],
    mut off: usize,
    arr_len: usize,
) -> Result<(HaskellSnapShotPool, usize), SerializationError> {
    if arr_len != 10 && arr_len != 11 {
        return Err(SerializationError::CborDecode(format!(
            "StakePoolSnapShot: expected array(10) or array(11), got array({arr_len})"
        )));
    }

    // [1] spssStakeRatio: tag(30) array(2)[int, int] — skip, not needed
    let n = skip_cbor_value(&data[off..])?;
    off += n;

    // [2] spssSelfDelegatedOwners: tag(258)? array([bytes(28)])
    let n = skip_set_tag(&data[off..])?;
    off += n;
    let (owners_len, n) = decode_array_len(&data[off..])?;
    off += n;
    let owners_cap = super::cbor_utils::bounded_alloc_capacity(
        owners_len,
        MAX_POOL_OWNERS,
        data.len().saturating_sub(off),
    )?;
    let mut self_delegated_owners = Vec::with_capacity(owners_cap);
    for _ in 0..owners_len {
        let (hash, n) = decode_hash28(&data[off..])?;
        off += n;
        self_delegated_owners.push(hash);
    }

    // [3] spssSelfDelegatedOwnersStake: uint — skip
    let n = skip_cbor_value(&data[off..])?;
    off += n;

    // [4] spssVrf: bytes(32)
    let (vrf_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    // [5] (array(11) only) spssBlsKey: StrictMaybe BlsKeyState = array(0) |
    // array(1)[BlsKeyState]. Only `SNothing` is accepted: a registered key is
    // refused, since the ledger has nowhere to carry it.
    if arr_len == 11 {
        off += expect_bls_key_nothing(&data[off..], "StakePoolSnapShot")?;
    }

    // [5|6] spssPledge: uint
    let (pledge, n) = decode_uint(&data[off..])?;
    off += n;

    // [6|7] spssCost: uint
    let (cost, n) = decode_uint(&data[off..])?;
    off += n;

    // [7] spssMargin: tag(30) array(2)[num, den]
    let ((margin_num, margin_den), n) = decode_rational(&data[off..])?;
    off += n;

    // [8] spssNumDelegators: uint (count of the pool's UNFILTERED delegator set,
    // zero-stake delegators included)
    let (num_delegators, n) = decode_uint(&data[off..])?;
    off += n;

    // [9] spssAccountId: Credential = array(2)[uint(0|1), bytes(28)].  Synthesise
    // the legacy 29-byte representation (0xE0/0xF0 + hash28) so downstream
    // consumers that take bytes [1..29] keep working.  Network nibble is
    // discarded by the consumer.
    let ((cred_tag, hash), n) = decode_credential(&data[off..])?;
    off += n;
    let mut reward_account = Vec::with_capacity(29);
    reward_account.push(if cred_tag == 0 { 0xE0 } else { 0xF0 });
    reward_account.extend_from_slice(hash.as_bytes());

    Ok((
        HaskellSnapShotPool {
            vrf_hash,
            pledge,
            cost,
            margin_num,
            margin_den,
            reward_account,
            // StakePoolSnapShot intentionally omits these — they live in
            // `PState.psStakePools` and are decoded in certstate.rs.
            owners: Vec::new(),
            relays: Vec::new(),
            metadata: None,
            self_delegated_owners,
            num_delegators: Some(num_delegators),
        },
        off,
    ))
}

// ── Relay decoding ─────────────────────────────────────────────────────────────
//
// Pool relays use the same CBOR encoding as in CertState.  The logic is
// duplicated here (rather than shared via a `pub` helper in certstate.rs) to
// keep each module self-contained and avoid coupling the snapshot decoder to
// internal certstate implementation details.

/// Decode a pool relay descriptor.
///
/// - `[0, port?, ipv4?, ipv6?]` → `SingleHostAddr`
/// - `[1, port?, dns_text]`     → `SingleHostName`
/// - `[2, dns_text]`            → `MultiHostName`
fn decode_relay(data: &[u8]) -> Result<(HaskellRelay, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    let (tag, n) = decode_uint(&data[off..])?;
    off += n;

    match tag {
        0 => {
            // SingleHostAddr: [0, port?, ipv4?, ipv6?]
            if arr_len != 4 {
                return Err(SerializationError::CborDecode(format!(
                    "SnapShot SingleHostAddr relay: expected array(4), got array({arr_len})"
                )));
            }

            // port: nullable uint
            let (is_null, n) = decode_null(&data[off..])?;
            off += n;
            let port = if is_null {
                None
            } else {
                let (p, n) = decode_uint(&data[off..])?;
                off += n;
                Some(p as u16)
            };

            // ipv4: nullable bytes(4)
            let (is_null, n) = decode_null(&data[off..])?;
            off += n;
            let ipv4 = if is_null {
                None
            } else {
                let (b, n) = decode_bytes(&data[off..])?;
                off += n;
                if b.len() == 4 {
                    Some([b[0], b[1], b[2], b[3]])
                } else {
                    None
                }
            };

            // ipv6: nullable bytes(16)
            let (is_null, n) = decode_null(&data[off..])?;
            off += n;
            let ipv6 = if is_null {
                None
            } else {
                let (b, n) = decode_bytes(&data[off..])?;
                off += n;
                if b.len() == 16 {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(b);
                    Some(arr)
                } else {
                    None
                }
            };

            Ok((HaskellRelay::SingleHostAddr(port, ipv4, ipv6), off))
        }
        1 => {
            // SingleHostName: [1, port?, dns_text]
            if arr_len != 3 {
                return Err(SerializationError::CborDecode(format!(
                    "SnapShot SingleHostName relay: expected array(3), got array({arr_len})"
                )));
            }

            // port: nullable uint
            let (is_null, n) = decode_null(&data[off..])?;
            off += n;
            let port = if is_null {
                None
            } else {
                let (p, n) = decode_uint(&data[off..])?;
                off += n;
                Some(p as u16)
            };

            // dns: text
            let (dns, n) = decode_text(&data[off..])?;
            off += n;

            Ok((HaskellRelay::SingleHostName(port, dns.to_string()), off))
        }
        2 => {
            // MultiHostName: [2, dns_text]
            if arr_len != 2 {
                return Err(SerializationError::CborDecode(format!(
                    "SnapShot MultiHostName relay: expected array(2), got array({arr_len})"
                )));
            }

            let (dns, n) = decode_text(&data[off..])?;
            off += n;

            Ok((HaskellRelay::MultiHostName(dns.to_string()), off))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "SnapShot Relay: unknown tag {tag}"
        ))),
    }
}

// ── Shared helpers ─────────────────────────────────────────────────────────────

/// Decode pool metadata: `null` or `array(2) [url_text, hash32]`.
///
/// Unlike the more general `decode_optional_anchor` in certstate.rs, pool
/// metadata in snapshot pool params is always either CBOR null or a plain
/// `array(2)` — there is no `StrictMaybe` wrapping here.
fn decode_optional_pool_metadata(
    data: &[u8],
) -> Result<(Option<(String, Hash32)>, usize), SerializationError> {
    // Check for CBOR null (0xf6)
    let (is_null, n) = decode_null(data)?;
    if is_null {
        return Ok((None, n));
    }

    let mut off = 0;
    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "SnapShot pool metadata: expected array(2) or null, got array({arr_len})"
        )));
    }

    let (url, n) = decode_text(&data[off..])?;
    off += n;
    let (hash, n) = decode_hash32(&data[off..])?;
    off += n;

    Ok((Some((url.to_string(), hash)), off))
}

/// Skip CBOR set tag 258 (`0xd9 0x01 0x02`) if present.
///
/// Returns the number of bytes consumed (3 if the tag is present, 0 if not).
fn skip_set_tag(data: &[u8]) -> Result<usize, SerializationError> {
    if data.len() >= 3 && data[0] == 0xd9 && data[1] == 0x01 && data[2] == 0x02 {
        Ok(3)
    } else {
        Ok(0)
    }
}
