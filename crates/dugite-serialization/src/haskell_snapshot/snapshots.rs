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
//! cardano-node 12.0.1 adds a fourth field to the mark, `msLeiosMaxKeyAge`.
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
//! SnapShotPool = array(9) [
//!   [0] pool_id:        bytes(28)           -- pool key hash (same as map key, skip)
//!   [1] vrf_hash:       bytes(32)
//!   [2] pledge:         uint
//!   [3] cost:           uint
//!   [4] margin:         tag(30) [num, den]
//!   [5] reward_account: bytes(29)
//!   [6] owners:         tag(258)? array([bytes(28)])
//!   [7] relays:         array([relay])
//!   [8] metadata:       null | array(2)[url, bytes]
//! ]
//! ```

use crate::error::SerializationError;
use crate::haskell_snapshot::cbor_utils::{
    decode_array_len, decode_bytes, decode_credential, decode_hash28, decode_hash28_set,
    decode_hash32, decode_null, decode_optional_bls_key_state, decode_optional_bls_public_key,
    decode_rational, decode_relay_ip, decode_relay_port, decode_reward_address, decode_seq,
    decode_text, decode_uint, MapReader,
};
use crate::haskell_snapshot::types::{
    HaskellLeiosSeat, HaskellRelay, HaskellRewardAccount, HaskellSnapShot, HaskellSnapShotPool,
    HaskellSnapShots,
};
use dugite_primitives::hash::Hash28;
use dugite_primitives::time::EpochNo;
use std::collections::HashMap;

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

    /// The array lengths of this slot's wrapper: cardano-node 11.2.x, then 12.0.1.
    fn wrapper_len(self) -> std::ops::RangeInclusive<usize> {
        match self {
            Slot::Mark => 3..=4,
            Slot::Set => 2..=2,
            Slot::Go => 1..=1,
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
///   cardano-node 12.0.1 (cardano-ledger-core `State/SnapShots.hs`) appends
///   `msLeiosMaxKeyAge::EpochInterval` to the mark.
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

    let mut snapshots = HaskellSnapShots::default();
    for slot in [Slot::Mark, Slot::Set, Slot::Go] {
        off += decode_snapshot_slot(&data[off..], slot, &mut snapshots)?;
    }

    // [3] fee: uint (accumulated fees not yet included in rewards)
    let (fee, n) = decode_uint(&data[off..])?;
    off += n;
    snapshots.fee = fee;

    Ok((snapshots, off))
}

/// Decode one slot of `SnapShots` into `into`: a bare `SnapShot` (11.0.1) or the wrapper around
/// one. See [`decode_snapshots`].
fn decode_snapshot_slot(
    data: &[u8],
    slot: Slot,
    into: &mut HaskellSnapShots,
) -> Result<usize, SerializationError> {
    // Peek: header, then the major type of the first element.
    let (arr_len, hdr) = decode_array_len(data)?;
    let first_major = data.get(hdr).map(|b| b >> 5).ok_or_else(|| {
        SerializationError::CborDecode(format!("{}: unexpected EOF", slot.name()))
    })?;
    // 11.0.1: the slot IS the SnapShot. From 11.2.x on it is a wrapper, and its first element is
    // the SnapShot.
    let bare = first_major == 5;
    if !bare && !slot.wrapper_len().contains(&arr_len) {
        return Err(SerializationError::CborDecode(format!(
            "{}: expected array({:?}), got array({arr_len})",
            slot.name(),
            slot.wrapper_len()
        )));
    }
    let mut off = if bare { 0 } else { hdr };
    let (snap, n) = decode_snapshot(&data[off..])?;
    off += n;
    match slot {
        Slot::Mark => into.mark = snap,
        Slot::Set => into.set = snap,
        Slot::Go => into.go = snap,
    }
    if bare {
        return Ok(off);
    }
    match slot {
        Slot::Mark => {
            let (epoch, n) = decode_uint(&data[off..])?;
            off += n;
            into.mark_epoch = Some(EpochNo(epoch));
            let (size, n) = decode_uint(&data[off..])?;
            off += n;
            into.mark_leios_committee_size = size.try_into().map_err(|_| {
                SerializationError::CborDecode(format!(
                    "MarkSnapShot: msLeiosCommitteeSize {size} does not fit a Word16"
                ))
            })?;
            if arr_len == 4 {
                let (age, n) = decode_uint(&data[off..])?;
                off += n;
                into.mark_leios_max_key_age = age.try_into().map_err(|_| {
                    SerializationError::CborDecode(format!(
                        "MarkSnapShot: msLeiosMaxKeyAge {age} does not fit a Word32"
                    ))
                })?;
            }
        }
        Slot::Set => {
            let (committee, n) = decode_seq(&data[off..], decode_leios_seat)?;
            off += n;
            into.set_leios_committee = committee;
        }
        Slot::Go => {}
    }
    Ok(off)
}

/// Decode `LeiosSeat = array(2) [seatWeight, StrictMaybe seatVKey]` (cardano-ledger-binary 12.0.1
/// `Encoding/EncCBOR.hs` L496-505).
fn decode_leios_seat(data: &[u8]) -> Result<(HaskellLeiosSeat, usize), SerializationError> {
    let (len, mut off) = decode_array_len(data)?;
    if len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "LeiosSeat: expected array(2), got array({len})"
        )));
    }
    let (weight, n) = decode_rational(&data[off..])?;
    off += n;
    let (public_key, n) = decode_optional_bls_public_key(&data[off..], "LeiosSeat key")?;
    off += n;
    Ok((HaskellLeiosSeat { weight, public_key }, off))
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
/// disambiguate the two layouts by peeking at field [0]: in the legacy
/// `StakePoolParams` CBORGroup it is the pool id (`bytes(28)`, major 2); in
/// the new `StakePoolSnapShot` it is `spssStake` (an integer, major 0).
///
/// ## Legacy `StakePoolParams` (cardano-node ≤ 10.6.2)
///
/// ```text
/// array(9) [
///   [0] pool_id:        bytes(28)       -- same as outer map key, skipped
///   [1] vrf_hash:       bytes(32)
///   [2] pledge:         uint
///   [3] cost:           uint
///   [4] margin:         tag(30)? [num, den]
///   [5] reward_account: bytes(29)
///   [6] owners:         tag(258)? array([bytes(28)])
///   [7] relays:         array([relay])
///   [8] metadata:       null | array(2)[url, bytes]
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
/// In the new layout, relays, metadata and owners that do not delegate to the
/// pool are NOT carried; `owners` is returned empty. `spssSelfDelegatedOwners`
/// [2] and `spssNumDelegators` [8] ARE carried and are decoded: they come from
/// the pool's unfiltered delegator set and cannot be recovered from the non-zero
/// `ActiveStake` half. The rewards depend on [2]: it is what the pledge is
/// compared with, and who gets no member reward.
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

    // Field [0] is the pool id in the legacy layout, a copy of the map key, and `spssStake`, an
    // integer, in the new one.
    if data.get(off).is_some_and(|byte| byte >> 5 == 0) {
        decode_new_snapshot_pool(data, off, arr_len)
    } else {
        let (_pool_id, n) = decode_hash28(&data[off..])?;
        decode_legacy_snapshot_pool(data, off + n, arr_len)
    }
}

/// Legacy `StakePoolParams` CBORGroup layout (cardano-node ≤ 10.6.2): nine fields. An
/// entry with more is refused: the ledger would miss what the field says.
fn decode_legacy_snapshot_pool(
    data: &[u8],
    mut off: usize,
    arr_len: usize,
) -> Result<(HaskellSnapShotPool, usize), SerializationError> {
    if arr_len != 9 {
        return Err(SerializationError::CborDecode(format!(
            "SnapShotPool: expected array(9), got array({arr_len})"
        )));
    }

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
    let (address, n) = decode_reward_address(&data[off..])
        .map_err(|e| SerializationError::CborDecode(format!("SnapShotPool[5]: {e}")))?;
    off += n;
    let reward_account = HaskellRewardAccount::Address(address);

    // [6] owners: CBOR set tag(258)? array([bytes(28)])
    // Definite up to 23 owners, indefinite above (Haskell `encodeSet`).
    let (owners, n) = decode_hash28_set(&data[off..])?;
    off += n;

    // [7] relays: array([relay])
    // `StrictSeq StakePoolRelay`: definite up to 23 relays, indefinite above
    // (Haskell `encodeSeq`).
    let (relays, n) = super::cbor_utils::decode_seq(&data[off..], decode_relay)?;
    off += n;

    // [8] metadata: null | array(2)[url, bytes]
    let (metadata, n) = decode_optional_pool_metadata(&data[off..])?;
    off += n;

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
            self_delegated_owners_stake: None,
            num_delegators: None,
            bls_key: None,
            stake: None,
        },
        off,
    ))
}

/// New `StakePoolSnapShot`: the 10-field cardano-node 11.0.1 layout, or the
/// 11-field cardano-node 11.2.x layout, which adds `spssBlsKey ::
/// StrictMaybe BlsKeyState` between `spssVrf` and `spssPledge`
/// (cardano-ledger-core 1.22.0.0; `State/SnapShots.hs` L280-294 at rev
/// 95b369053fd3). The array length picks the layout.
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

    // [0] spssStake, [1] spssStakeRatio: tag(30) array(2)[int, int]
    let (stake, n) = decode_uint(&data[off..])?;
    off += n;
    let (ratio, n) = decode_rational(&data[off..])?;
    off += n;

    // [2] spssSelfDelegatedOwners: tag(258)? array([bytes(28)])
    let (self_delegated_owners, n) = decode_hash28_set(&data[off..])?;
    off += n;

    // [3] spssSelfDelegatedOwnersStake: uint
    let (self_delegated_owners_stake, n) = decode_uint(&data[off..])?;
    off += n;

    // [4] spssVrf: bytes(32)
    let (vrf_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    // [5] (array(11) only) spssBlsKey: StrictMaybe BlsKeyState
    let mut bls_key = None;
    if arr_len == 11 {
        let (key, n) = decode_optional_bls_key_state(&data[off..], "StakePoolSnapShot BLS key")?;
        off += n;
        bls_key = key;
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

    // [9] spssAccountId: Credential = array(2)[uint(0|1), bytes(28)], without a network.
    let ((cred_tag, hash), n) = decode_credential(&data[off..])?;
    off += n;
    let reward_account = HaskellRewardAccount::Id {
        script: cred_tag != 0,
        hash,
    };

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
            self_delegated_owners_stake: Some(self_delegated_owners_stake),
            num_delegators: Some(num_delegators),
            bls_key,
            stake: Some((stake, ratio)),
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
            let (port, n) = decode_relay_port(&data[off..])?;
            off += n;

            // ipv4: nullable bytes(4)
            let (ipv4, n) = decode_relay_ip(&data[off..])?;
            off += n;

            // ipv6: nullable bytes(16)
            let (ipv6, n) = decode_relay_ip(&data[off..])?;
            off += n;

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
            let (port, n) = decode_relay_port(&data[off..])?;
            off += n;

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

/// Decode pool metadata: `null` or `array(2) [url_text, bytes]` (`pmHash :: ByteArray`).
///
/// Unlike the more general `decode_optional_anchor` in certstate.rs, pool
/// metadata in snapshot pool params is always either CBOR null or a plain
/// `array(2)` — there is no `StrictMaybe` wrapping here.
pub(super) fn decode_optional_pool_metadata(
    data: &[u8],
) -> Result<(Option<super::certstate::UrlAndBytes>, usize), SerializationError> {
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
    let (hash, n) = decode_bytes(&data[off..])?;
    off += n;

    Ok((Some((url.to_string(), hash.to_vec())), off))
}
