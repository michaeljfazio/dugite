//! Decoder for the Haskell `CertState` snapshot format.
//!
//! CertState contains three sub-states:
//!
//! ```text
//! CertState = array(3) [
//!   VState  — DRep registrations + committee state + dormant epochs
//!   PState  — pool registrations, future params, retirements, VRF hashes
//!   DState  — staking accounts, genesis delegates, instantaneous rewards
//! ]
//! ```
//!
//! Each sub-state is decoded independently and the results are assembled into
//! [`HaskellCertState`].

use crate::error::SerializationError;
use crate::haskell_snapshot::cbor_utils::{
    decode_array_len, decode_bls_key, decode_bytes, decode_credential, decode_hash28,
    decode_hash28_set, decode_hash32, decode_int, decode_null, decode_optional_bls_key_state,
    decode_rational, decode_relay_ip, decode_relay_port, decode_reward_address, decode_seq,
    decode_text, decode_uint, MapReader,
};
use crate::haskell_snapshot::types::{
    HaskellAccountState, HaskellCertState, HaskellCommitteeAuth, HaskellDRep, HaskellDRepState,
    HaskellDState, HaskellPState, HaskellRelay, HaskellRewardAccount, HaskellStakePoolState,
    HaskellVState,
};
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use std::collections::{HashMap, HashSet};

/// Decode a complete `CertState = array(3) [VState, PState, DState]`.
///
/// Returns `(cert_state, bytes_consumed)`.
pub fn decode_certstate(data: &[u8]) -> Result<(HaskellCertState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 3 {
        return Err(SerializationError::CborDecode(format!(
            "CertState: expected array(3), got array({arr_len})"
        )));
    }

    // [0] VState
    let (vstate, n) = decode_vstate(&data[off..])?;
    off += n;

    // [1] PState
    let (pstate, n) = decode_pstate(&data[off..])?;
    off += n;

    // [2] DState
    let (dstate, n) = decode_dstate(&data[off..])?;
    off += n;

    Ok((
        HaskellCertState {
            vstate,
            pstate,
            dstate,
        },
        off,
    ))
}

/// The length of the optional tag 258 of a set.
fn set_tag(data: &[u8]) -> usize {
    if data.starts_with(&[0xd9, 0x01, 0x02]) {
        3
    } else {
        0
    }
}

// ── VState ────────────────────────────────────────────────────────────────────

/// Decode `VState = array(3) [dreps, committeeState, dormantEpochs]`.
fn decode_vstate(data: &[u8]) -> Result<(HaskellVState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 3 {
        return Err(SerializationError::CborDecode(format!(
            "VState: expected array(3), got array({arr_len})"
        )));
    }

    // [0] dreps: map(credential → DRepState)
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut dreps = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (cred, n) = decode_credential(&data[off..])?;
        off += n;
        let (state, n) = decode_drep_state(&data[off..])?;
        off += n;
        dreps.insert(cred, state);
    }
    off += reader.finish(&data[off..])?;

    // [1] committeeState: map((tag,credential) → CommitteeAuth)
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut committee_state = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (cred, n) = decode_credential(&data[off..])?;
        off += n;
        let (auth, n) = decode_committee_auth(&data[off..])?;
        off += n;
        committee_state.insert(cred, auth);
    }
    off += reader.finish(&data[off..])?;

    // [2] dormantEpochs: uint
    let (dormant_epochs, n) = decode_uint(&data[off..])?;
    off += n;

    Ok((
        HaskellVState {
            dreps,
            committee_state,
            dormant_epochs,
        },
        off,
    ))
}

/// Decode `DRepState = array(4) [expiry, anchor, deposit, delegators_set]`.
///
/// Field 3 is `drepDelegs`, the stake credentials that delegate to the DRep.
pub(super) fn decode_drep_state(
    data: &[u8],
) -> Result<(HaskellDRepState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "DRepState: expected array(4), got array({arr_len})"
        )));
    }

    // [0] expiry: uint (epoch number)
    let (expiry, n) = decode_uint(&data[off..])?;
    off += n;

    // [1] anchor: null | array(2) [url, hash32]
    let (anchor, n) = decode_optional_anchor(&data[off..])?;
    off += n;

    // [2] deposit: uint
    let (deposit, n) = decode_uint(&data[off..])?;
    off += n;

    // [3] drepDelegs :: Set (Credential Staking), tag 258 or a plain array
    off += set_tag(&data[off..]);
    let (delegators, n) = decode_seq(&data[off..], decode_credential)?;
    off += n;

    Ok((
        HaskellDRepState {
            expiry: EpochNo(expiry),
            deposit,
            anchor,
            delegators,
        },
        off,
    ))
}

/// Decode `CommitteeAuth = array(2) [tag, payload]`.
///
/// - tag 0: `[0, credential]` → `Hot(type, hash28)`
/// - tag 1: `[1, null | anchor]` → `Resigned(option)`
fn decode_committee_auth(data: &[u8]) -> Result<(HaskellCommitteeAuth, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "CommitteeAuth: expected array(2), got array({arr_len})"
        )));
    }

    let (tag, n) = decode_uint(&data[off..])?;
    off += n;

    match tag {
        0 => {
            // Hot credential: [0, credential]
            let ((cred_type, hash), n) = decode_credential(&data[off..])?;
            off += n;
            Ok((HaskellCommitteeAuth::Hot(cred_type, hash), off))
        }
        1 => {
            // Resigned: [1, null | anchor]
            let (anchor, n) = decode_optional_anchor(&data[off..])?;
            off += n;
            Ok((HaskellCommitteeAuth::Resigned(anchor), off))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "CommitteeAuth: unknown tag {tag}"
        ))),
    }
}

// ── PState ────────────────────────────────────────────────────────────────────

/// Decode `PState = array(4) [vrfKeyHashes, stakePools, futurePoolParams, retirements]`, to
/// which cardano-node 12.0.1 adds a fifth, `blsKeyHashes`.
fn decode_pstate(data: &[u8]) -> Result<(HaskellPState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 4 && arr_len != 5 {
        return Err(SerializationError::CborDecode(format!(
            "PState: expected array(4|5), got array({arr_len})"
        )));
    }

    // [0] vrfKeyHashes: map(bytes(32) → uint)
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut vrf_key_hashes = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (hash, n) = decode_hash32(&data[off..])?;
        off += n;
        let (count, n) = decode_uint(&data[off..])?;
        off += n;
        vrf_key_hashes.insert(hash, count);
    }
    off += reader.finish(&data[off..])?;

    // [1] stakePools: map(bytes(28) → StakePoolState(9|10|11))
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut stake_pools = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (pool_id, n) = decode_hash28(&data[off..])?;
        off += n;
        let (pool, n) = decode_stake_pool_state(&data[off..])?;
        off += n;
        stake_pools.insert(pool_id, pool);
    }
    off += reader.finish(&data[off..])?;

    // [2] futureStakePoolParams: map(bytes(28) → PoolParams)
    //
    // Bug #504 root cause: PoolParams ≠ StakePoolState. PoolParams is the
    // standard CDDL `pool_params` array(9) [operator (pool_id, 28B), vrf_hash
    // (32B), pledge, cost, margin, reward_account, owners, relays, metadata].
    // StakePoolState (which lives in `stakePools`) is array(10) (array(11) from
    // cardano-node 11.2.x, with `spsBlsKey` after the vrf hash) starting with
    // vrf_hash (32B) — no operator field because the map key already pins it.
    //
    // The old decoder reused `decode_stake_pool_state` here and tried to read
    // a 32-byte vrf_hash where PoolParams encodes a 28-byte operator, causing
    // a hard decode failure on any snapshot containing pending pool registrations.
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut future_pool_params = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (pool_id, n) = decode_hash28(&data[off..])?;
        off += n;
        let (params, n) = decode_pool_params(&data[off..])?;
        off += n;
        future_pool_params.insert(pool_id, params);
    }
    off += reader.finish(&data[off..])?;

    // [3] retirements: map(bytes(28) → uint)
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut retirements = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (pool_id, n) = decode_hash28(&data[off..])?;
        off += n;
        let (epoch, n) = decode_uint(&data[off..])?;
        off += n;
        retirements.insert(pool_id, EpochNo(epoch));
    }
    off += reader.finish(&data[off..])?;

    // [4] blsKeyHashes: set(bytes(32))
    let mut bls_key_hashes = HashSet::new();
    if arr_len == 5 {
        off += set_tag(&data[off..]);
        let (hashes, n) = decode_seq(&data[off..], decode_hash32)?;
        off += n;
        bls_key_hashes.extend(hashes);
    }

    Ok((
        HaskellPState {
            vrf_key_hashes,
            stake_pools,
            future_pool_params,
            retirements,
            bls_key_hashes,
        },
        off,
    ))
}

/// Decode the reward account of a pool: `bytes(29)`, an address, or `array(2)[0 | 1, bytes(28)]`,
/// a credential without a network. `field` names it in an error.
pub(super) fn decode_reward_account(
    data: &[u8],
    field: &str,
) -> Result<(HaskellRewardAccount, usize), SerializationError> {
    match data.first() {
        Some(byte) if byte >> 5 == 2 => {
            let (address, n) = decode_reward_address(data)
                .map_err(|e| SerializationError::CborDecode(format!("{field}: {e}")))?;
            Ok((HaskellRewardAccount::Address(address), n))
        }
        Some(byte) if byte >> 5 == 4 => {
            let ((tag, hash), n) = decode_credential(data)?;
            let script = tag != 0;
            Ok((HaskellRewardAccount::Id { script, hash }, n))
        }
        Some(byte) => Err(SerializationError::CborDecode(format!(
            "{field} reward_account: expected bytes(29) or array(2), got major type {} at byte \
             {byte:#04x}",
            byte >> 5
        ))),
        None => Err(SerializationError::CborDecode(format!(
            "{field} reward_account: unexpected EOF"
        ))),
    }
}

/// Decode a `StakePoolState` (array of 9, 10 or 11 fields).
///
/// The tenth field is the set of delegators. The cardano-node 11.2.x form is
/// `array(11)`: it adds `spsBlsKey :: StrictMaybe BlsKeyState` right after
/// `spsVrf` (cardano-ledger-core 1.22.0.0, `State/StakePool.hs` `EncCBOR
/// StakePoolState` at rev 95b369053fd3).
fn decode_stake_pool_state(
    data: &[u8],
) -> Result<(HaskellStakePoolState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if !(9..=11).contains(&arr_len) {
        return Err(SerializationError::CborDecode(format!(
            "StakePoolState: expected array(9), array(10) or array(11), got array({arr_len})"
        )));
    }

    // [0] vrf_hash: bytes(32)
    let (vrf_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    // (array(11) only) spsBlsKey: StrictMaybe BlsKeyState
    let mut bls_key = None;
    if arr_len == 11 {
        let (key, n) = decode_optional_bls_key_state(&data[off..], "StakePoolState BLS key")?;
        off += n;
        bls_key = key;
    }

    // [1] pledge: uint
    let (pledge, n) = decode_uint(&data[off..])?;
    off += n;

    // [2] cost: uint
    let (cost, n) = decode_uint(&data[off..])?;
    off += n;

    // [3] margin: rational (tag30 [num, den])
    let ((margin_num, margin_den), n) = decode_rational(&data[off..])?;
    off += n;

    // [4] reward_account
    //
    // cardano-node ≤ 10.6.2 (`StakePoolState.spsAccountAddress :: AccountAddress`):
    //     bytes(29) = 1-byte header (network ID + cred-type nibble) + bytes(28) hash
    //
    // cardano-node ≥ 11.0.1 (`StakePoolState.spsAccountId :: AccountId = Credential Staking`,
    // cardano-ledger commit 71b57dd6 2026-02-19): the network ID is dropped and
    // the value is encoded as `array(2)[uint(0|1), bytes(28)]`.
    //
    // `decode_reward_account` takes both.
    let (reward_account, n) = decode_reward_account(&data[off..], "StakePoolState[4]")?;
    off += n;

    // [5] owners: set (tag 258) or plain array of bytes(28)
    // Definite up to 23 owners, indefinite above (Haskell `encodeSet`).
    let (owners, n) = decode_hash28_set(&data[off..])?;
    off += n;

    // [6] relays: array of relay encodings
    // `StrictSeq StakePoolRelay`: definite up to 23 relays, indefinite above
    // (Haskell `encodeSeq`).
    let (relays, n) = decode_seq(&data[off..], decode_relay)?;
    off += n;

    // [7] metadata: null | array(2) [url, bytes]
    let (metadata, n) = decode_optional_pool_metadata(&data[off..])?;
    off += n;

    // [8] deposit: uint
    let (deposit, n) = decode_uint(&data[off..])?;
    off += n;

    // [9] delegators: set of credentials (array(10) and array(11))
    let mut delegators = None;
    if arr_len >= 10 {
        off += set_tag(&data[off..]);
        let (credentials, n) = decode_seq(&data[off..], decode_credential)?;
        off += n;
        delegators = Some(credentials);
    }

    Ok((
        HaskellStakePoolState {
            vrf_hash,
            pledge,
            cost,
            margin_num,
            margin_den,
            reward_account,
            owners,
            relays,
            metadata,
            deposit,
            bls_key,
            delegators,
        },
        off,
    ))
}

/// Decode a `psFutureStakePoolParams` map value.
///
/// Cardano-node 11.0.1 / cardano-ledger HEAD encodes this as CDDL `pool_params`:
/// `array(9) [operator(28B), vrf_hash(32B), pledge, cost, margin, reward_account,
/// owners, relays, metadata]` (see `cardano-ledger-shelley` commit `da53415156c0`,
/// 2025-11-05, which reverted a brief in-development change that had stored
/// `StakePoolState` in this field).
///
/// For backward compatibility with fixtures captured from the intermediate
/// in-development cardano-ledger (between commits `b1f299dfa89c` [2025-08-11] and
/// `da53415156c0` [2025-11-05]), we also accept the `StakePoolState` layout —
/// `array(10) [vrf_hash(32B), pledge, …, deposit, delegators]` — when the length
/// is 10. We dispatch on array length: 9 = `StakePoolParams`, 10 = legacy
/// `StakePoolState`.
///
/// We discard the operator/pool_id (when present) because the caller already
/// has it from the map key. `deposit` synthesises to 0 for `StakePoolParams`
/// since pending registrations have not paid the deposit yet.
fn decode_pool_params(data: &[u8]) -> Result<(HaskellStakePoolState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    match arr_len {
        9 => {
            // array(9) has two known shapes:
            //   - released 11.0.1 CDDL `pool_params`: [operator(28B), vrf(32B), ...]
            //   - intermediate dev fixtures (preview e1259):
            //     `StakePoolState` minus delegators: [vrf(32B), pledge, …, deposit]
            //
            // Peek at the first field's bytestring length to discriminate:
            // 28 → real PoolParams; 32 → legacy StakePoolState-shape.
            let first_len_byte = data.get(off).copied().ok_or_else(|| {
                SerializationError::CborDecode(
                    "PoolParams: unexpected EOF after array header".into(),
                )
            })?;
            // `0x58 0x1c` = bytes(28); `0x58 0x20` = bytes(32); both have
            // major type 2 (`0x58` = major 2 + info 24 = 1-byte follow-on len).
            // Use the LENGTH byte (data[off + 1]) when major-info is 24.
            if first_len_byte == 0x58 {
                let len_byte = data.get(off + 1).copied().unwrap_or(0);
                match len_byte {
                    0x1c => decode_pool_params_with_key(data, off, false),
                    0x20 => decode_legacy_pool_state_array9(data, off),
                    n => Err(SerializationError::CborDecode(format!(
                        "PoolParams[0]: expected bytes(28) or bytes(32), got bytes({n})"
                    ))),
                }
            } else {
                Err(SerializationError::CborDecode(format!(
                    "PoolParams[0]: expected bytestring (major 2, info 24), got byte {first_len_byte:#04x}"
                )))
            }
        }
        // Twelve's `StakePoolParams` with a BLS key: the operator, 28 bytes, comes first.
        10 if data[off..].starts_with(&[0x58, 0x1c]) => {
            decode_pool_params_with_key(data, off, true)
        }
        10 => {
            // Released `StakePoolState` shape — the live `psStakePools` layout.
            // Forward to the live-pool decoder; it re-reads the array header,
            // so pass the full `data` slice (not `&data[off..]`).
            let (pool, n_inner) = decode_stake_pool_state(data)?;
            Ok((pool, n_inner))
        }
        n => Err(SerializationError::CborDecode(format!(
            "PoolParams: expected array(9) or array(10), got array({n})"
        ))),
    }
}

/// Decode the legacy intermediate-HEAD `psFutureStakePoolParams` shape:
/// `array(9) [vrf_hash(32B), pledge, cost, margin, reward_account, owners,
/// relays, metadata, deposit]` — i.e. `StakePoolState` minus the
/// `delegators` set. Only emitted by unreleased cardano-ledger commits between
/// `b1f299dfa89c` (2025-08-11) and `da53415156c0` (2025-11-05), but our preview
/// epoch 1259 test fixture happens to capture this format.
fn decode_legacy_pool_state_array9(
    data: &[u8],
    mut off: usize,
) -> Result<(HaskellStakePoolState, usize), SerializationError> {
    // [0] vrf_hash: bytes(32)
    let (vrf_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    // [1..8] same as StakePoolState[1..8] (pledge … deposit). We inline the
    // reads rather than refactor decode_stake_pool_state.
    let (pledge, n) = decode_uint(&data[off..])?;
    off += n;
    let (cost, n) = decode_uint(&data[off..])?;
    off += n;
    let ((margin_num, margin_den), n) = decode_rational(&data[off..])?;
    off += n;

    let (reward_account, n) = decode_reward_account(&data[off..], "legacy PoolState[4]")?;
    off += n;

    // Definite up to 23 owners, indefinite above (Haskell `encodeSet`).
    let (owners, n) = decode_hash28_set(&data[off..])?;
    off += n;

    // `StrictSeq StakePoolRelay`: definite up to 23 relays, indefinite above
    // (Haskell `encodeSeq`).
    let (relays, n) = decode_seq(&data[off..], decode_relay)?;
    off += n;

    let (metadata, n) = decode_optional_pool_metadata(&data[off..])?;
    off += n;

    let (deposit, n) = decode_uint(&data[off..])?;
    off += n;

    Ok((
        HaskellStakePoolState {
            vrf_hash,
            pledge,
            cost,
            margin_num,
            margin_den,
            reward_account,
            owners,
            relays,
            metadata,
            deposit,
            bls_key: None,
            delegators: None,
        },
        off,
    ))
}

/// Decode the 11.0.1+ CDDL `pool_params` shape (`array(9)` without
/// `delegators`/`deposit`, with `operator` as the leading field).
///
/// Called after [`decode_pool_params`] has already consumed the array(9)
/// header at byte 0; `off` points one byte past it.
///
/// With a `sppBlsKey` cardano-node 12.0.1 writes an `array(10)`, the key after the VRF hash
/// (cardano-ledger-core 12.0.1 `State/StakePool.hs` L790-815); without one, still nine fields.
fn decode_pool_params_with_key(
    data: &[u8],
    mut off: usize,
    has_bls_key: bool,
) -> Result<(HaskellStakePoolState, usize), SerializationError> {
    // [0] operator: bytes(28) — pool ID, already known from the map key, discard.
    let (_operator, n) = decode_hash28(&data[off..])?;
    off += n;

    // [1] vrf_hash: bytes(32)
    let (vrf_hash, n) = decode_hash32(&data[off..])?;
    off += n;

    let mut bls_key = None;
    if has_bls_key {
        let (key, n) = decode_bls_key(&data[off..])?;
        off += n;
        bls_key = Some(key);
    }

    // [2] pledge: uint
    let (pledge, n) = decode_uint(&data[off..])?;
    off += n;

    // [3] cost: uint
    let (cost, n) = decode_uint(&data[off..])?;
    off += n;

    // [4] margin: rational
    let ((margin_num, margin_den), n) = decode_rational(&data[off..])?;
    off += n;

    // [5] reward_account — same dual encoding as StakePoolState[4]:
    //   - legacy bytes(29) = header byte + bytes(28)
    //   - 11.0.1+         = array(2)[uint(0|1), bytes(28)] (AccountId = Credential)
    let (reward_account, n) = decode_reward_account(&data[off..], "PoolParams[5]")?;
    off += n;

    // [6] owners: set (tag 258) or plain array of bytes(28)
    // Definite up to 23 owners, indefinite above (Haskell `encodeSet`).
    let (owners, n) = decode_hash28_set(&data[off..])?;
    off += n;

    // [7] relays: array of relay encodings
    // `StrictSeq StakePoolRelay`: definite up to 23 relays, indefinite above
    // (Haskell `encodeSeq`).
    let (relays, n) = decode_seq(&data[off..], decode_relay)?;
    off += n;

    // [8] metadata: null | array(2) [url, bytes]
    let (metadata, n) = decode_optional_pool_metadata(&data[off..])?;
    off += n;

    Ok((
        HaskellStakePoolState {
            vrf_hash,
            pledge,
            cost,
            margin_num,
            margin_den,
            reward_account,
            owners,
            relays,
            metadata,
            // PoolParams has no deposit field — pending pools haven't paid yet.
            deposit: 0,
            bls_key,
            delegators: None,
        },
        off,
    ))
}

/// Decode a pool relay descriptor.
///
/// - `[0, port?, ipv4?, ipv6?]` → SingleHostAddr
/// - `[1, port?, dns_text]`     → SingleHostName
/// - `[2, dns_text]`            → MultiHostName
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
                    "SingleHostAddr relay: expected array(4), got array({arr_len})"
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
                    "SingleHostName relay: expected array(3), got array({arr_len})"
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
                    "MultiHostName relay: expected array(2), got array({arr_len})"
                )));
            }

            let (dns, n) = decode_text(&data[off..])?;
            off += n;

            Ok((HaskellRelay::MultiHostName(dns.to_string()), off))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "Relay: unknown tag {tag}"
        ))),
    }
}

// ── DState ────────────────────────────────────────────────────────────────────

/// Decode `GenDelegPair = array(2) [delegate, vrf]`.
fn decode_gen_deleg_pair(data: &[u8]) -> Result<((Hash28, Hash32), usize), SerializationError> {
    let (len, mut off) = decode_array_len(data)?;
    if len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "GenDelegPair: expected array(2), got array({len})"
        )));
    }
    let (delegate, n) = decode_hash28(&data[off..])?;
    off += n;
    let (vrf, n) = decode_hash32(&data[off..])?;
    off += n;
    Ok(((delegate, vrf), off))
}

/// Decode `DState = array(4) [accounts, futureGenDelegs, genDelegs, iRewards]`.
fn decode_dstate(data: &[u8]) -> Result<(HaskellDState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "DState: expected array(4), got array({arr_len})"
        )));
    }

    // [0] accounts: map(credential → ConwayAccountState(4))
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut accounts = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (cred, n) = decode_credential(&data[off..])?;
        off += n;
        let (acct, n) = decode_account_state(&data[off..])?;
        off += n;
        accounts.insert(cred, acct);
    }
    off += reader.finish(&data[off..])?;

    // [1] futureGenDelegs: map(array(2)[slot, bytes(28)] → array(2)[bytes(28), bytes(32)])
    // (`FutureGenDeleg`, cardano-ledger 95b369053fd3, `State/CertState.hs` L106-123). Conway
    // has no certificate that adds one, but its translation keeps those of Babbage
    // (`Conway/Translation.hs` L132-134).
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut future_gen_delegs = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (key_len, n) = decode_array_len(&data[off..])?;
        off += n;
        if key_len != 2 {
            return Err(SerializationError::CborDecode(format!(
                "futureGenDelegs key: expected array(2), got array({key_len})"
            )));
        }
        let (slot, n) = decode_uint(&data[off..])?;
        off += n;
        let (gen_key, n) = decode_hash28(&data[off..])?;
        off += n;
        let (pair, n) = decode_gen_deleg_pair(&data[off..])?;
        off += n;
        future_gen_delegs.insert((slot, gen_key), pair);
    }
    off += reader.finish(&data[off..])?;

    // [2] genDelegs: map(bytes(28) → array(2)[bytes(28), bytes(32)])
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut genesis_delegates = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (gen_key, n) = decode_hash28(&data[off..])?;
        off += n;

        let (pair, n) = decode_gen_deleg_pair(&data[off..])?;
        off += n;

        genesis_delegates.insert(gen_key, pair);
    }
    off += reader.finish(&data[off..])?;

    // [3] iRewards: array(4) [reserves_map, treasury_map, delta_reserves, delta_treasury]
    let (irewards_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if irewards_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "InstantaneousRewards: expected array(4), got array({irewards_len})"
        )));
    }

    // reserves_map: map(credential → uint)
    let (i_rewards_reserves, n) = decode_credential_coin_map(&data[off..])?;
    off += n;

    // treasury_map: map(credential → uint)
    let (i_rewards_treasury, n) = decode_credential_coin_map(&data[off..])?;
    off += n;

    // `DeltaCoin` is an unbounded `Integer` in cardano-ledger. No sum of a pot is near 64 bits.
    let delta = |data: &[u8], field: &str| {
        decode_int(data).map_err(|e| {
            SerializationError::CborDecode(format!("InstantaneousRewards {field}: {e}"))
        })
    };

    // delta_reserves: int (signed)
    let (delta_reserves, n) = delta(&data[off..], "deltaReserves")?;
    off += n;

    // delta_treasury: int (signed)
    let (delta_treasury, n) = delta(&data[off..], "deltaTreasury")?;
    off += n;

    Ok((
        HaskellDState {
            accounts,
            future_gen_delegs,
            genesis_delegates,
            i_rewards_reserves,
            i_rewards_treasury,
            delta_reserves,
            delta_treasury,
        },
        off,
    ))
}

/// Decode `ConwayAccountState = array(4) [balance, deposit, pool?, drep?]`.
fn decode_account_state(data: &[u8]) -> Result<(HaskellAccountState, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if arr_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "AccountState: expected array(4), got array({arr_len})"
        )));
    }

    // [0] balance: uint
    let (balance, n) = decode_uint(&data[off..])?;
    off += n;

    // [1] deposit: uint
    let (deposit, n) = decode_uint(&data[off..])?;
    off += n;

    // [2] pool_delegation: null | bytes(28)
    let (is_null, n) = decode_null(&data[off..])?;
    off += n;
    let pool_delegation = if is_null {
        None
    } else {
        let (hash, n) = decode_hash28(&data[off..])?;
        off += n;
        Some(hash)
    };

    // [3] drep_delegation: null | DRep encoding
    let (is_null, n) = decode_null(&data[off..])?;
    off += n;
    let drep_delegation = if is_null {
        None
    } else {
        let (drep, n) = decode_drep(&data[off..])?;
        off += n;
        Some(drep)
    };

    Ok((
        HaskellAccountState {
            balance,
            deposit,
            pool_delegation,
            drep_delegation,
        },
        off,
    ))
}

/// Decode a DRep delegation target.
///
/// - `[0, bytes(28)]` → KeyHash
/// - `[1, bytes(28)]` → ScriptHash
/// - `[2]`            → AlwaysAbstain
/// - `[3]`            → AlwaysNoConfidence
pub(super) fn decode_drep(data: &[u8]) -> Result<(HaskellDRep, usize), SerializationError> {
    let mut off = 0;

    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    let (tag, n) = decode_uint(&data[off..])?;
    off += n;

    match tag {
        0 => {
            if arr_len != 2 {
                return Err(SerializationError::CborDecode(format!(
                    "DRep KeyHash: expected array(2), got array({arr_len})"
                )));
            }
            let (hash, n) = decode_hash28(&data[off..])?;
            off += n;
            Ok((HaskellDRep::KeyHash(hash), off))
        }
        1 => {
            if arr_len != 2 {
                return Err(SerializationError::CborDecode(format!(
                    "DRep ScriptHash: expected array(2), got array({arr_len})"
                )));
            }
            let (hash, n) = decode_hash28(&data[off..])?;
            off += n;
            Ok((HaskellDRep::ScriptHash(hash), off))
        }
        2 => {
            if arr_len != 1 {
                return Err(SerializationError::CborDecode(format!(
                    "DRep AlwaysAbstain: expected array(1), got array({arr_len})"
                )));
            }
            Ok((HaskellDRep::AlwaysAbstain, off))
        }
        3 => {
            if arr_len != 1 {
                return Err(SerializationError::CborDecode(format!(
                    "DRep AlwaysNoConfidence: expected array(1), got array({arr_len})"
                )));
            }
            Ok((HaskellDRep::AlwaysNoConfidence, off))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "DRep: unknown tag {tag}"
        ))),
    }
}

// ── Shared helpers ────────────────────────────────────────────────────────────

/// Decode an optional anchor.
///
/// Haskell encodes `StrictMaybe Anchor` in several ways depending on context:
/// - CBOR null (`0xf6`) → `None`
/// - `[]` (array(0)) → `None` (StrictMaybe SNothing)
/// - `[array(2)[url, hash]]` (array(1)) → `Some` (StrictMaybe SJust wrapping the anchor)
/// - `array(2)[url, hash]` directly → `Some` (plain anchor, used in pool metadata)
fn decode_optional_anchor(
    data: &[u8],
) -> Result<(Option<(String, Hash32)>, usize), SerializationError> {
    decode_optional_url_and(data, decode_hash32)
}

/// `PoolMetadata`: the URL and the hash's bytes.
pub(super) type UrlAndBytes = (String, Vec<u8>);

/// Pool metadata: as [`decode_optional_anchor`], but `pmHash :: ByteArray` has any length.
fn decode_optional_pool_metadata(
    data: &[u8],
) -> Result<(Option<UrlAndBytes>, usize), SerializationError> {
    decode_optional_url_and(data, |d| decode_bytes(d).map(|(b, n)| (b.to_vec(), n)))
}

fn decode_optional_url_and<T>(
    data: &[u8],
    decode_hash: impl Fn(&[u8]) -> Result<(T, usize), SerializationError>,
) -> Result<(Option<(String, T)>, usize), SerializationError> {
    // Check for CBOR null first.
    let (is_null, n) = decode_null(data)?;
    if is_null {
        return Ok((None, n));
    }

    let mut off = 0;
    let (arr_len, n) = decode_array_len(&data[off..])?;
    off += n;

    match arr_len {
        0 => {
            // StrictMaybe SNothing = empty array
            Ok((None, off))
        }
        1 => {
            // StrictMaybe SJust: unwrap the inner array(2) [url, hash]
            let (inner_len, n) = decode_array_len(&data[off..])?;
            off += n;
            if inner_len != 2 {
                return Err(SerializationError::CborDecode(format!(
                    "Anchor inner: expected array(2), got array({inner_len})"
                )));
            }
            let (url, n) = decode_text(&data[off..])?;
            off += n;
            let (hash, n) = decode_hash(&data[off..])?;
            off += n;
            Ok((Some((url.to_string(), hash)), off))
        }
        2 => {
            // Plain anchor: array(2) [url, hash] (used for pool metadata)
            let (url, n) = decode_text(&data[off..])?;
            off += n;
            let (hash, n) = decode_hash(&data[off..])?;
            off += n;
            Ok((Some((url.to_string(), hash)), off))
        }
        _ => Err(SerializationError::CborDecode(format!(
            "Anchor: unexpected array({arr_len})"
        ))),
    }
}

/// Credential-keyed coin map used by instantaneous rewards.
type CredentialCoinMap = HashMap<(u8, Hash28), u64>;

/// Decode a `map(credential → uint)` used by instantaneous rewards.
fn decode_credential_coin_map(
    data: &[u8],
) -> Result<(CredentialCoinMap, usize), SerializationError> {
    let mut off = 0;

    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;

    let mut map = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (cred, n) = decode_credential(&data[off..])?;
        off += n;
        let (coin, n) = decode_uint(&data[off..])?;
        off += n;
        map.insert(cred, coin);
    }
    off += reader.finish(&data[off..])?;

    Ok((map, off))
}

#[cfg(test)]
mod tests {
    use super::{decode_dstate, decode_reward_account, decode_stake_pool_state};
    use crate::haskell_snapshot::types::HaskellRewardAccount;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::network::NetworkId;
    use std::collections::HashMap;

    /// `StrictMaybe BlsKeyState`, `SJust`: `array(1)[BlsKeyState]`,
    /// `BlsKeyState = array(2)[BlsKey, EpochNo]`, `BlsKey = array(2)[bstr(96), bstr(48)]`
    /// (`State/StakePool.hs` `EncCBOR BlsKey`, `EncCBOR BlsKeyState`).
    fn some_bls_key() -> Vec<u8> {
        let mut v = vec![0x81, 0x82, 0x58, 0xc0];
        v.extend([0x11u8; 192]);
        v.push(0x0a); // registered in epoch 10
        v
    }

    /// `StakePoolState` fields after `spsVrf`, in `EncCBOR StakePoolState` order,
    /// written by hand from the Haskell encoder (cardano-ledger rev 95b369053fd3):
    /// pledge 1000, cost 340000, margin 3/20, account (key, 0xBB..), owners {},
    /// relays [], metadata null, deposit 500000, delegators {}.
    fn tail() -> Vec<u8> {
        let mut v = vec![0x19, 0x03, 0xe8];
        v.extend([0x1a, 0x00, 0x05, 0x30, 0x20]);
        v.extend([0xd8, 0x1e, 0x82, 0x03, 0x14]);
        v.extend([0x82, 0x00, 0x58, 0x1c]);
        v.extend([0xBBu8; 28]);
        v.extend([0xd9, 0x01, 0x02, 0x80]);
        v.push(0x80);
        v.push(0xf6);
        v.extend([0x1a, 0x00, 0x07, 0xa1, 0x20]);
        v.extend([0xd9, 0x01, 0x02, 0x80]);
        v
    }

    fn pool_state(len: u8, bls: Option<Vec<u8>>) -> Vec<u8> {
        let mut v = vec![0x80 | len, 0x58, 0x20];
        v.extend([0x83u8; 32]);
        if let Some(b) = bls {
            v.extend(b);
        }
        v.extend(tail());
        v
    }

    /// `pmHash :: ByteArray`: a pool whose metadata hash is not 32 bytes long is imported as it
    /// is, where a governance anchor still holds exactly 32.
    #[test]
    fn a_pool_metadata_hash_of_any_length_is_imported() {
        for len in [0usize, 20, 31, 32, 33, 64] {
            let hash = vec![0xab; len];
            let mut wire = vec![0x82, 0x61, b'u'];
            wire.extend(crate::cbor::encode_bytes(&hash));
            let (md, n) = super::decode_optional_pool_metadata(&wire)
                .unwrap_or_else(|e| panic!("{len} bytes: {e}"));
            let want = (Some(("u".to_string(), hash)), wire.len());
            assert_eq!((md, n), want);
            // The mark, set and go snapshots have a decoder of their own.
            let in_snapshot = super::super::snapshots::decode_optional_pool_metadata(&wire)
                .unwrap_or_else(|e| panic!("{len} bytes in a stake snapshot: {e}"));
            assert_eq!(in_snapshot, want);
            assert_eq!(
                super::decode_optional_anchor(&wire).is_ok(),
                len == 32,
                "{len} bytes as an anchor"
            );
        }
    }

    /// cardano-node 11.2.x writes `StakePoolState` as `array(11)` with `spsBlsKey` after
    /// `spsVrf` (cardano-ledger-core 1.22.0.0); 11.0.1 wrote `array(10)` without it.
    /// Every field after the key must decode the same from either layout.
    #[test]
    fn stake_pool_state_decodes_the_11_0_1_and_11_2_x_layouts() {
        let layouts = [
            ("11.0.1 array(10)", pool_state(10, None)),
            (
                "11.2.x array(11), SNothing",
                pool_state(11, Some(vec![0x80])),
            ),
        ];
        for (name, bytes) in layouts {
            let (p, consumed) =
                decode_stake_pool_state(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(consumed, bytes.len(), "{name}: consumed every byte");
            assert_eq!(p.vrf_hash.as_bytes(), &[0x83u8; 32], "{name}");
            assert_eq!((p.pledge, p.cost), (1000, 340_000), "{name}");
            assert_eq!((p.margin_num, p.margin_den), (3, 20), "{name}");
            let account = HaskellRewardAccount::Id {
                script: false,
                hash: Hash28::from_bytes([0xBB; 28]),
            };
            assert_eq!(p.reward_account, account, "{name}");
            assert_eq!(p.deposit, 500_000, "{name}");
        }
    }

    /// The network of a credential is that of the node. An address keeps its own.
    #[test]
    fn a_reward_account_without_a_network_gets_that_of_the_node() {
        let hash = [0xBB; 28];
        for (tag, testnet, mainnet) in [(0, 0xe0, 0xe1), (1, 0xf0, 0xf1)] {
            let id = [&[0x82, tag, 0x58, 0x1c][..], &hash].concat();
            let (account, n) = decode_reward_account(&id, "test").unwrap();
            assert_eq!(n, id.len());
            for (network, header) in [(NetworkId::Testnet, testnet), (NetworkId::Mainnet, mainnet)]
            {
                let address = [&[header][..], &hash].concat();
                assert_eq!(account.to_address(network), address);

                let wire = [&[0x58, 0x1d][..], &address].concat();
                let (account, n) = decode_reward_account(&wire, "test").unwrap();
                assert_eq!(n, wire.len());
                assert_eq!(account.to_address(NetworkId::Testnet), address);
                assert_eq!(account.to_address(NetworkId::Mainnet), address);
            }
        }
        for wire in [&[][..], &[0x00], &[0xf6]] {
            let e = decode_reward_account(wire, "PoolParams[5]").unwrap_err();
            assert!(
                e.to_string().contains("PoolParams[5] reward_account"),
                "{e}"
            );
        }
    }

    fn reward_address(header: u8, len: usize) -> Vec<u8> {
        let mut address = vec![0xBB; len];
        if let Some(first) = address.first_mut() {
            *first = header;
        }
        crate::cbor::encode_bytes(&address)
    }

    /// cardano-ledger 8af7a3a915, `Address.hs` L930-931: only the lowest bit, the network, and
    /// bit 4, key or script, are free.
    #[test]
    fn a_reward_address_with_another_header_is_refused() {
        for header in 0..=0xff {
            let good = matches!(header, 0xe0 | 0xe1 | 0xf0 | 0xf1);
            let read = decode_reward_account(&reward_address(header, 29), "test");
            assert_eq!(read.is_ok(), good, "header {header:#04x}");
        }
    }

    #[test]
    fn a_reward_address_of_another_length_is_refused() {
        for len in [0, 1, 28, 30, 57] {
            let wire = reward_address(0xe1, len);
            let e = decode_reward_account(&wire, "PoolParams[5]").unwrap_err();
            let e = e.to_string();
            assert!(e.contains("PoolParams[5]"), "{len} bytes: {e}");
            assert!(e.contains(&format!("length {len},")), "{len} bytes: {e}");
        }
    }

    #[test]
    fn a_reward_account_of_an_unknown_credential_tag_is_refused() {
        for tag in [&[0x02][..], &[0x19, 0x01, 0x00], &[0x19, 0x01, 0x01]] {
            let id = [&[0x82][..], tag, &[0x58, 0x1c], &[0xBB; 28]].concat();
            assert!(decode_reward_account(&id, "test").is_err(), "tag {tag:x?}");
        }
    }

    /// A registered BLS key (`SJust BlsKeyState`, cardano-ledger-core 12.0.1).
    #[test]
    fn stake_pool_state_has_its_registered_bls_key() {
        let bytes = pool_state(11, Some(some_bls_key()));
        let (pool, consumed) = decode_stake_pool_state(&bytes).unwrap();
        assert_eq!(consumed, bytes.len());
        let key = super::super::types::HaskellBlsKey::State {
            public_key: vec![0x11; 192],
            registered_in: dugite_primitives::time::EpochNo(10),
        };
        assert_eq!(pool.bls_key, Some(key));
        assert_eq!(pool.deposit, 500_000);
    }

    /// An `array(12)` is not any layout: refused, not guessed at.
    #[test]
    fn stake_pool_state_refuses_an_unknown_length() {
        let mut bytes = pool_state(11, Some(vec![0x80]));
        bytes[0] = 0x8c;
        assert!(decode_stake_pool_state(&bytes).is_err());
    }

    /// A pending genesis key delegation of the Babbage era is in the state of a Conway node
    /// until its slot is reached.
    #[test]
    fn a_pending_genesis_key_delegation_is_imported() {
        let hash = |byte: u8, len: u8| [vec![0x58, len], vec![byte; usize::from(len)]].concat();
        let dstate = |key: &[u8]| {
            let mut data = vec![0x84, 0xa0, 0xa1];
            data.extend_from_slice(key);
            data.extend(hash(0x11, 28));
            data.push(0x82);
            data.extend(hash(0x22, 28));
            data.extend(hash(0x33, 32));
            // genDelegs, and the instantaneous rewards.
            data.extend([0xa0, 0x84, 0xa0, 0xa0, 0x00, 0x00]);
            data
        };
        let data = dstate(&[0x82, 0x19, 0x03, 0xe8]);
        let (got, consumed) = decode_dstate(&data).unwrap();
        assert_eq!(consumed, data.len());
        let want = (
            (1000, Hash28::from_bytes([0x11; 28])),
            (
                Hash28::from_bytes([0x22; 28]),
                Hash32::from_bytes([0x33; 32]),
            ),
        );
        assert_eq!(got.future_gen_delegs, HashMap::from([want]));
        assert!(got.genesis_delegates.is_empty());

        // A key of another shape is refused, not skipped.
        assert!(decode_dstate(&dstate(&[0x83, 0x19, 0x03, 0xe8])).is_err());
    }

    /// A `DState` with nothing in it but these two deltas between the pots.
    fn dstate_with_deltas(reserves: &[u8], treasury: &[u8]) -> Vec<u8> {
        [
            &[0x84, 0xa0, 0xa0, 0xa0, 0x84, 0xa0, 0xa0][..],
            reserves,
            treasury,
        ]
        .concat()
    }

    #[test]
    fn a_mir_delta_outside_64_signed_bits_is_refused_by_name() {
        let (read, _) = decode_dstate(&dstate_with_deltas(&[0x20], &[0x01])).unwrap();
        assert_eq!((read.delta_reserves, read.delta_treasury), (-1, 1));

        let above = [0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0];
        for (field, wire) in [
            ("deltaReserves", dstate_with_deltas(&above, &[0])),
            ("deltaTreasury", dstate_with_deltas(&[0], &above)),
        ] {
            let e = decode_dstate(&wire).unwrap_err().to_string();
            assert!(e.contains(field), "{field}: {e}");
        }
    }
}
