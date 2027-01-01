pub mod cbor_utils;
pub mod certstate;
pub mod govstate;
pub mod pparams;
pub mod praos;
mod reward_update;
pub mod snapshots;
pub mod types;

pub use certstate::decode_certstate;
pub use govstate::{
    decode_govstate, decode_proposals_with_roots, HaskellGovRoots, HaskellProposals,
};
pub use pparams::{decode_cost_models, decode_min_fee_ref_script, decode_pparams};
pub use praos::decode_praos_state;
pub use snapshots::decode_snapshots;
pub use types::*;

use crate::error::SerializationError;
use crate::mempack::compact::MultiAssetLayout;
use cbor_utils::{
    decode_array_len, decode_credential, decode_hash28, decode_hash32, decode_rational,
    decode_uint, decode_with_origin_len, skip_cbor_value, MapReader,
};
use dugite_primitives::block::EbReferencesAnnouncement;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::{EpochNo, SlotNo};
use std::collections::HashMap;

/// Decode a complete Haskell `ExtLedgerState` state file (e.g. from a Mithril
/// ancillary archive or cardano-node `--save-state` dump).
///
/// The outer structure is:
/// ```text
/// state_file = array(2) [version = 1 | 3, ExtLedgerState]
/// ExtLedgerState = array(2|3) [HFC_Ledger_Telescope, HeaderState, PerasState]
/// ```
///
/// ouroboros-consensus 5.x (cardano-node 11.2) added the `PerasState`; 4.x (cardano-node
/// 11.1) and older write two elements. Its `decodeExtLedgerState` accepts both
/// (`Ouroboros/Consensus/Ledger/Extended.hs` L454-507 at
/// 88ae3dbc203891130b77247d9efd0f5606da1533, release 5.5.0.0).
///
/// cardano-node 12.0.1 writes version 3 (ouroboros-consensus 12.0.1 `Storage/LedgerDB/Snapshots.hs`
/// L456-483). The states inside have no version of their own any more, and the `NewEpochState` is
/// laid out differently.
///
/// This function navigates the HFC telescope structures to reach the current era's
/// `ShelleyLedgerState` and `PraosState`, then calls the sub-decoders from
/// Tasks 2-6 to populate a [`HaskellLedgerState`].
pub fn decode_state_file(data: &[u8]) -> Result<HaskellLedgerState, SerializationError> {
    let mut off = 0;

    // ── Outer wrapper: array(2) [version, ExtLedgerState] ──────────────────
    let (outer_len, n) = decode_array_len(data)?;
    off += n;
    if outer_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "state file: expected array(2), got array({outer_len})"
        )));
    }

    let (version, n) = decode_uint(&data[off..])?;
    off += n;
    let layout = match version {
        1 => FileLayout::V1,
        3 => FileLayout::V3,
        _ => {
            return Err(SerializationError::CborDecode(format!(
                "state file: expected version 1 or 3, got {version}"
            )))
        }
    };

    // ── ExtLedgerState: array(2|3) [ledger_telescope, header_state, peras_state] ──
    let (ext_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if ext_len != 2 && ext_len != 3 {
        return Err(SerializationError::CborDecode(format!(
            "ExtLedgerState: expected array(2|3), got array({ext_len})"
        )));
    }

    // ── Ledger telescope ───────────────────────────────────────────────────
    let (
        tip_slot,
        tip_block_no,
        tip_hash,
        epoch,
        new_epoch_state,
        extra,
        blocks_after_voting,
        era_starts,
        n,
    ) = decode_ledger_telescope(&data[off..], layout)?;
    off += n;

    // ── Header state: array(2) [WithOrigin(AnnTip), consensus_telescope] ──
    let (praos_state, n) = decode_header_state(&data[off..], layout)?;
    off += n;
    if praos_state.leios_announcement.is_some() != (era_starts.len() > 6) {
        return Err(SerializationError::CborDecode(
            "PraosState: a Leios announcement belongs to Dijkstra, and only there".into(),
        ));
    }

    // ── Peras state: dugite has no Peras, so only its shape is checked ─────
    if ext_len == 3 {
        off += check_peras_state(&data[off..])?;
    }

    // `readIncremental` refuses `TrailingBytes` (`Ouroboros/Consensus/Util/CBOR.hs` L221-224).
    if off != data.len() {
        return Err(SerializationError::CborDecode(format!(
            "state file: {} bytes after the ExtLedgerState",
            data.len() - off
        )));
    }

    let ExtraEpochFields {
        last_tick_slot,
        last_eb_announcement,
    } = extra;

    Ok(HaskellLedgerState {
        tables_layout: match layout {
            FileLayout::V1 => MultiAssetLayout::Regions,
            FileLayout::V3 => MultiAssetLayout::Packed,
        },
        last_tick_slot,
        last_eb_announcement,
        tip_slot,
        tip_block_no,
        tip_hash,
        epoch,
        era: era_starts.last().map_or(Era::Byron, |(era, _)| *era),
        era_starts,
        blocks_after_voting: Some(blocks_after_voting),
        new_epoch_state,
        praos_state,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
// Internal helpers
// ═══════════════════════════════════════════════════════════════════════════════

/// The version of a `state` file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileLayout {
    /// cardano-node up to 11.2.x: each state inside has a version of its own.
    V1,
    /// cardano-node 12.0.1: they have none.
    V3,
}

/// What cardano-node 12.0.1 adds to the `NewEpochState`.
#[derive(Default)]
struct ExtraEpochFields {
    last_tick_slot: Option<SlotNo>,
    last_eb_announcement: Option<HaskellEbAnnouncement>,
}

/// Check the shape of a `PerasState` and return its length.
///
/// ```text
/// PerasState = array(2) [resolver, Maybe PerasRoundNo]
/// resolver   = array(2) [0, reason] | array(3) [1, Maybe context, Maybe context]
/// ```
///
/// ouroboros-consensus 88ae3dbc203891130b77247d9efd0f5606da1533 `Ledger/Peras.hs` L76-103 and
/// `Peras/Context.hs` L265-301. A context is skipped unread.
fn check_peras_state(data: &[u8]) -> Result<usize, SerializationError> {
    let error = |what: &str| {
        Err(SerializationError::CborDecode(format!(
            "PerasState: {what}"
        )))
    };
    let maybe = |data: &[u8]| -> Result<usize, SerializationError> {
        match decode_array_len(data)? {
            (0, n) => Ok(n),
            (1, n) => Ok(n + skip_cbor_value(&data[n..])?),
            (len, _) => error(&format!("expected a Maybe, got array({len})")),
        }
    };
    let (len, mut off) = decode_array_len(data)?;
    if len != 2 {
        return error(&format!("expected array(2), got array({len})"));
    }
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    let (tag, n) = decode_uint(&data[off..])?;
    off += n;
    match (len, tag) {
        (2, 0) => off += cbor_utils::decode_bytes(&data[off..])?.1,
        (3, 1) => {
            off += maybe(&data[off..])?;
            off += maybe(&data[off..])?;
        }
        _ => return error(&format!("resolver array({len}) with tag {tag}")),
    }
    Ok(off + maybe(&data[off..])?)
}

/// The era of an HFC telescope of `tele_len` elements: the last element is the current era,
/// at index `tele_len - 1` (Byron 0, Shelley 1, ..., Conway 6, Dijkstra 7).
pub(crate) fn telescope_era(tele_len: usize) -> Result<Era, SerializationError> {
    tele_len
        .checked_sub(1)
        .and_then(|i| u16::try_from(i).ok())
        .and_then(Era::from_era_index)
        .ok_or_else(|| {
            SerializationError::CborDecode(format!(
                "ledger telescope: array({tele_len}) names no known era"
            ))
        })
}

/// Navigate the HFC ledger telescope to the current era, Conway or Dijkstra, and decode the
/// `ShelleyLedgerState` payload.
///
/// Returns `(tip_slot, tip_block_no, tip_hash, epoch, new_epoch_state, extra fields,
/// blocks_after_voting, era_starts, bytes_consumed)`.
#[allow(clippy::type_complexity)]
fn decode_ledger_telescope(
    data: &[u8],
    layout: FileLayout,
) -> Result<
    (
        SlotNo,
        u64,
        Hash32,
        EpochNo,
        HaskellNewEpochState,
        ExtraEpochFields,
        u32,
        Vec<(Era, EpochNo)>,
        usize,
    ),
    SerializationError,
> {
    let mut off = 0;

    // The telescope is an array(N) where N = era_index + 1.
    // Conway is era index 6, so N=7.
    let (tele_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if tele_len < 1 {
        return Err(SerializationError::CborDecode(
            "ledger telescope: empty array".into(),
        ));
    }

    // The current era is the last telescope element: era index N-1 (Byron 0 ... Conway 6,
    // Dijkstra 7). The reference scripts of the snapshot's UTxO are decoded with that era's
    // grammar (Allegra's `Timelock` through Conway; Dijkstra's adds tag 6).
    let era = telescope_era(tele_len)?;
    if !matches!(era, Era::Conway | Era::Dijkstra) {
        return Err(SerializationError::CborDecode(format!(
            "the snapshot is of the {era:?} era; only a Conway or Dijkstra one can be imported"
        )));
    }
    if era == Era::Dijkstra && layout == FileLayout::V1 {
        return Err(SerializationError::CborDecode(
            "the snapshot is of the Dijkstra era as a cardano-node before 12.0.1 had it, which no \
             chain ever was in"
                .into(),
        ));
    }

    // Past eras (indices 0..N-2): each is array(2) [start_bound, end_bound].
    let mut starts = Vec::with_capacity(tele_len);
    for i in 0..tele_len - 1 {
        let (past_len, n) = decode_array_len(&data[off..])?;
        off += n;
        if past_len != 2 {
            return Err(SerializationError::CborDecode(format!(
                "ledger telescope past era {i}: expected array(2), got array({past_len})"
            )));
        }
        starts.push(decode_bound(&data[off..])?.0);
        off += skip_cbor_value(&data[off..])?; // start_bound
        off += skip_cbor_value(&data[off..])?; // end_bound: the start of the next era
    }

    // Current era (last element): array(2) [start_bound, current_state].
    let (cur_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if cur_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "ledger telescope current era: expected array(2), got array({cur_len})"
        )));
    }
    let (start, n) = decode_bound(&data[off..])?;
    off += n;
    starts.push(start);
    if !starts.is_sorted() {
        return Err(SerializationError::CborDecode(format!(
            "ledger telescope: the eras start in the epochs {starts:?}, not in ascending order"
        )));
    }
    let era_starts = (0u16..)
        .map_while(Era::from_era_index)
        .zip(starts)
        .filter(|(era, _)| *era != Era::Byron)
        .collect();

    // Version 1: current_state = array(2) [shelley_version=2, ShelleyLedgerState]. Version 3: the
    // ShelleyLedgerState itself.
    if layout == FileLayout::V1 {
        let (cs_len, n) = decode_array_len(&data[off..])?;
        off += n;
        if cs_len != 2 {
            return Err(SerializationError::CborDecode(format!(
                "current_state: expected array(2), got array({cs_len})"
            )));
        }
        let (shelley_ver, n) = decode_uint(&data[off..])?;
        off += n;
        if shelley_ver != 2 {
            return Err(SerializationError::CborDecode(format!(
                "ShelleyLedgerState version: expected 2, got {shelley_ver}"
            )));
        }
    }

    // ShelleyLedgerState = array(3|4) [tip, NewEpochState, transition, peras?]
    let (sls_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if sls_len != 3 && sls_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "ShelleyLedgerState: expected array(3|4), got array({sls_len})"
        )));
    }

    // [0] WithOrigin(ShelleyTip)
    let (tip_slot, tip_block_no, tip_hash, n) = decode_shelley_tip(&data[off..])?;
    off += n;

    // [1] NewEpochState
    let (epoch, new_epoch_state, extra, n) = decode_new_epoch_state(&data[off..], era)?;
    off += n;

    // [2] ShelleyTransition: `shelleyAfterVoting :: Word32` (`Shelley/Ledger/Ledger.hs`
    // L818-827).
    let (after_voting, n) = decode_uint(&data[off..])?;
    off += n;
    let after_voting = u32::try_from(after_voting).map_err(|_| {
        SerializationError::CborDecode(format!(
            "ShelleyTransition: {after_voting} blocks after the voting deadline is not a Word32"
        ))
    })?;

    // [3] peras_round: StrictMaybe — skip if present (array(4) format)
    if sls_len == 4 {
        off += skip_cbor_value(&data[off..])?;
    }

    Ok((
        tip_slot,
        tip_block_no,
        tip_hash,
        epoch,
        new_epoch_state,
        extra,
        after_voting,
        era_starts,
        off,
    ))
}

/// The epoch of a `Bound`, and the bound's length.
///
/// `Bound = array(3|4) [time, slot, epoch, perasRound?]`, ouroboros-consensus
/// 88ae3dbc203891130b77247d9efd0f5606da1533 `HardFork/History/Summary.hs` L573-600. The time is
/// in picoseconds and can be a bignum; it is skipped unread, as is the Peras round.
fn decode_bound(data: &[u8]) -> Result<(EpochNo, usize), SerializationError> {
    let (len, mut off) = decode_array_len(data)?;
    if len != 3 && len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "bound of an era: expected array(3|4), got array({len})"
        )));
    }
    off += skip_cbor_value(&data[off..])?;
    let (_slot, n) = decode_uint(&data[off..])?;
    off += n;
    let (epoch, n) = decode_uint(&data[off..])?;
    off += n;
    if len == 4 {
        off += skip_cbor_value(&data[off..])?;
    }
    Ok((EpochNo(epoch), off))
}

/// Decode `WithOrigin(ShelleyTip)`:
/// - `[]` (array(0)) = Origin → slot 0, block 0, zero hash
/// - `[ShelleyTip]` where ShelleyTip = `array(3) [slot, blockNo, hash]`
fn decode_shelley_tip(data: &[u8]) -> Result<(SlotNo, u64, Hash32, usize), SerializationError> {
    let mut off = 0;
    let (present, n) = decode_with_origin_len(data)?;
    off += n;

    match present {
        None => {
            // Origin — no tip yet.
            Ok((SlotNo(0), 0, Hash32::ZERO, off))
        }
        Some(_) => {
            // Decode inner ShelleyTip = array(3) [slot, blockNo, hash]
            let (tip_len, n) = decode_array_len(&data[off..])?;
            off += n;
            if tip_len != 3 {
                return Err(SerializationError::CborDecode(format!(
                    "ShelleyTip: expected array(3), got array({tip_len})"
                )));
            }
            let (slot, n) = decode_uint(&data[off..])?;
            off += n;
            let (block_no, n) = decode_uint(&data[off..])?;
            off += n;
            let (hash, n) = decode_hash32(&data[off..])?;
            off += n;
            Ok((SlotNo(slot), block_no, hash, off))
        }
    }
}

/// Decode `NewEpochState = array(7) [...]` and return `(epoch, HaskellNewEpochState, consumed)`.
fn decode_new_epoch_state(
    data: &[u8],
    era: Era,
) -> Result<(EpochNo, HaskellNewEpochState, ExtraEpochFields, usize), SerializationError> {
    let core = decode_new_epoch_state_core(data, era, false)?;
    Ok((core.epoch, core.state, core.extra, core.length))
}

/// What [`decode_new_epoch_state_core`] reads.
struct DecodedEpochState {
    epoch: EpochNo,
    state: HaskellNewEpochState,
    extra: ExtraEpochFields,
    utxo: Vec<HaskellUtxoEntry>,
    length: usize,
}

/// Shared body of [`decode_new_epoch_state`] and [`decode_bare_new_epoch_state`].
///
/// `inline_utxo` selects what happens to `UTxOState[0]`. A node's `state` file
/// is an `EmptyMK` snapshot whose UTxO lives in the sibling tables file, so
/// production leaves it skipped (`false`). A bare `NewEpochState` dumped by the
/// cardano-ledger ImpSpec harness carries the UTxO inline (`true`).
///
/// Both layouts have seven fields. Up to cardano-node 11.2.x they are `[nesEL, nesBprev, nesBcur,
/// nesEs, nesRu, nesPd, stashedAVVMAddresses]`; cardano-node 12.0.1 puts `nesLastTickSlotNo` first
/// and has no `nesPd` (cardano-ledger 12.0.1 `Shelley/LedgerState/Types.hs`). The second field
/// tells them apart: a map there, the epoch here.
fn decode_new_epoch_state_core(
    data: &[u8],
    era: Era,
    inline_utxo: bool,
) -> Result<DecodedEpochState, SerializationError> {
    let mut off = 0;

    let (nes_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if nes_len != 7 {
        return Err(SerializationError::CborDecode(format!(
            "NewEpochState: expected array(7), got array({nes_len})"
        )));
    }

    let first = skip_cbor_value(&data[off..])?;
    let has_last_tick = data.get(off + first).is_some_and(|byte| byte >> 5 == 0);
    let mut extra = ExtraEpochFields::default();
    if has_last_tick {
        let (slot, n) = decode_uint(&data[off..])?;
        off += n;
        extra.last_tick_slot = Some(SlotNo(slot));
    }

    // [0] epoch: uint
    let (epoch_val, n) = decode_uint(&data[off..])?;
    off += n;
    let epoch = EpochNo(epoch_val);

    // [1] blocksMadePrev: map(bytes(28) → uint)
    let (blocks_made_prev, n) = decode_blocks_made_map(&data[off..])?;
    off += n;

    // [2] blocksMadeCur: map(bytes(28) → uint)
    let (blocks_made_cur, n) = decode_blocks_made_map(&data[off..])?;
    off += n;

    // [3] EpochState = array(4) [ChainAccountState, LedgerState, SnapShots, NonMyopic]
    let (es_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if es_len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "EpochState: expected array(4), got array({es_len})"
        )));
    }

    // [3][0] ChainAccountState = array(2) [treasury, reserves]
    let (cas_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if cas_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "ChainAccountState: expected array(2), got array({cas_len})"
        )));
    }
    let (treasury, n) = decode_uint(&data[off..])?;
    off += n;
    let (reserves, n) = decode_uint(&data[off..])?;
    off += n;

    // [3][1] LedgerState = array(2|3) [CertState, UTxOState, lastEbAnnouncement?]
    let (ls, skipped_utxo_entries, n) = decode_ledger_state_core(&data[off..], era, inline_utxo)?;
    off += n;
    let HaskellBareLedgerState {
        cert_state,
        utxo,
        deposited,
        fees,
        gov_state,
        instant_stake,
        donation,
        last_eb_announcement,
    } = ls;
    extra.last_eb_announcement = last_eb_announcement;

    // [3][2] SnapShots
    let (snapshots, n) = decode_snapshots(&data[off..])?;
    off += n;

    // [3][3] NonMyopic = array(2) [likelihoodsNM, rewardPotNM]
    let (non_myopic, n) = decode_nonmyopic(&data[off..])?;
    off += n;

    // [4] nesRu: StrictMaybe PulsingRewUpdate
    let (reward_update, n) = reward_update::decode_reward_update(&data[off..])?;
    off += n;

    // [5] PoolDistr = array(2) [map, total_stake], up to cardano-node 11.2.x
    let (pool_distr, pool_distr_total_stake) = if has_last_tick {
        (HashMap::new(), 0)
    } else {
        let (pool_distr, total, n) = decode_pool_distr(&data[off..])?;
        off += n;
        (pool_distr, total)
    };

    // [6] stashedAVVM: null (Conway era)
    off += skip_cbor_value(&data[off..])?;

    // Copy PParams from gov_state into the top-level struct.
    let cur_pparams = gov_state.cur_pparams.clone();
    let prev_pparams = gov_state.prev_pparams.clone();

    let new_epoch_state = HaskellNewEpochState {
        epoch,
        blocks_made_prev,
        blocks_made_cur,
        treasury,
        reserves,
        cur_pparams,
        prev_pparams,
        deposited,
        fees,
        donation,
        cert_state,
        snapshots,
        pool_distr,
        pool_distr_total_stake,
        gov_state,
        instant_stake,
        non_myopic,
        reward_update,
        skipped_utxo_entries,
    };

    Ok(DecodedEpochState {
        epoch,
        state: new_epoch_state,
        extra,
        utxo,
        length: off,
    })
}

/// Decode `LedgerState = array(2) [CertState, UTxOState]`, to which cardano-node 12.0.1 adds a
/// third field, `lsLastEbAnnouncement :: StrictMaybe EbAnnouncement`.
///
/// `UTxOState = array(6) [utxo, deposited, fees, GovState, instantStake, donation]`.
/// See [`decode_new_epoch_state_core`] for what `inline_utxo` selects. Returned with the state
/// is the number of UTxO entries that were skipped.
fn decode_ledger_state_core(
    data: &[u8],
    era: Era,
    inline_utxo: bool,
) -> Result<(HaskellBareLedgerState, u64, usize), SerializationError> {
    let mut off = 0;

    let (ls_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if ls_len != 2 && ls_len != 3 {
        return Err(SerializationError::CborDecode(format!(
            "LedgerState: expected array(2|3), got array({ls_len})"
        )));
    }

    // CertState
    let (cert_state, n) = decode_certstate(&data[off..])?;
    off += n;

    // UTxOState = array(6) [utxo, deposited, fees, GovState, instantStake, donation]
    let (us_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if us_len != 6 {
        return Err(SerializationError::CborDecode(format!(
            "UTxOState: expected array(6), got array({us_len})"
        )));
    }

    // [0] utxo_map. cardano-node writes it empty and never uses what it reads there: its
    // tables replace it before every block (`stowLedgerTables`, ouroboros-consensus
    // 88ae3dbc2038, `Shelley/Ledger/Ledger.hs` L428-496).
    let mut skipped_utxo_entries = 0;
    let utxo = if inline_utxo {
        let (entries, n) = decode_inline_utxo(&data[off..])?;
        off += n;
        entries
    } else {
        let (mut reader, n) = MapReader::new(&data[off..])?;
        off += n;
        while reader.has_next(&data[off..])? {
            off += skip_cbor_value(&data[off..])?;
            off += skip_cbor_value(&data[off..])?;
            skipped_utxo_entries += 1;
        }
        off += reader.finish(&data[off..])?;
        Vec::new()
    };

    // [1] deposited: uint
    let (deposited, n) = decode_uint(&data[off..])?;
    off += n;

    // [2] fees: uint
    let (fees, n) = decode_uint(&data[off..])?;
    off += n;

    // [3] GovState (ConwayGovState)
    let (gov_state, n) = decode_govstate(&data[off..], era)?;
    off += n;

    // [4] instantStake: map(credential → coin)
    let (instant_stake, n) = decode_instant_stake_map(&data[off..])?;
    off += n;

    // [5] donation: uint
    let (donation, n) = decode_uint(&data[off..])?;
    off += n;

    // LedgerState[2] lsLastEbAnnouncement
    let mut last_eb_announcement = None;
    if ls_len == 3 {
        let (announcement, n) = cbor_utils::decode_strict_maybe(
            &data[off..],
            "lsLastEbAnnouncement",
            decode_eb_announcement,
        )?;
        off += n;
        last_eb_announcement = announcement;
    }

    Ok((
        HaskellBareLedgerState {
            cert_state,
            utxo,
            deposited,
            fees,
            gov_state,
            instant_stake,
            donation,
            last_eb_announcement,
        },
        skipped_utxo_entries,
        off,
    ))
}

/// Decode `EbAnnouncement = array(4) [EbReferencesAnnouncement, slot, header hash, isApplied]`
/// (cardano-ledger-core 12.0.1 `State/Leios.hs` L152-167).
fn decode_eb_announcement(
    data: &[u8],
) -> Result<(HaskellEbAnnouncement, usize), SerializationError> {
    let (len, mut off) = decode_array_len(data)?;
    if len != 4 {
        return Err(SerializationError::CborDecode(format!(
            "EbAnnouncement: expected array(4), got array({len})"
        )));
    }
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    if len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "EbReferencesAnnouncement: expected array(2), got array({len})"
        )));
    }
    let (announcement, n) = decode_eb_references(&data[off..])?;
    off += n;
    let (slot, n) = decode_uint(&data[off..])?;
    off += n;
    let (header_hash, n) = decode_hash32(&data[off..])?;
    off += n;
    let is_applied = match data.get(off) {
        Some(0xf4) => false,
        Some(0xf5) => true,
        other => {
            return Err(SerializationError::CborDecode(format!(
                "EbAnnouncement: ebIsApplied is not a boolean: {other:x?}"
            )))
        }
    };
    let announcement = HaskellEbAnnouncement {
        announcement,
        slot: SlotNo(slot),
        header_hash,
        is_applied,
    };
    Ok((announcement, off + 1))
}

/// The hash and the size of an endorser block, two items without an array header.
pub(crate) fn decode_eb_references(
    data: &[u8],
) -> Result<(EbReferencesAnnouncement, usize), SerializationError> {
    let (hash, off) = decode_hash32(data)?;
    let (size, n) = decode_uint(&data[off..])?;
    let size = size.try_into().map_err(|_| {
        SerializationError::CborDecode(format!("EbReferencesAnnouncement: size {size} > Word32"))
    })?;
    Ok((EbReferencesAnnouncement { hash, size }, off + n))
}

/// Decode an inline `UTxO` map: `map(bytes(34, MemPack TxIn) → bytes(MemPack TxOut))`.
///
/// The value is the era's `MemPack` TxOut wrapped as a CBOR byte string (the
/// `EncCBOR (BabbageTxOut era)` instance is `encodeMemPack`), i.e. the same
/// payload [`crate::mempack::txout::decode_mempack_txout`] decodes from a node's
/// tables file.
fn decode_inline_utxo(data: &[u8]) -> Result<(Vec<HaskellUtxoEntry>, usize), SerializationError> {
    let mut off = 0;
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;

    let mut entries = Vec::with_capacity(reader.size_hint().min(1 << 16));
    while reader.has_next(&data[off..])? {
        // Key: `EncCBOR TxIn` is `encodeMemPack`, i.e. a CBOR byte string of
        // the 34-byte `MemPack TxIn` = `TxId(32) || TxIx(Word16)`. This is the
        // LEDGER's own instance (host-native Word16, little-endian on the x86-64
        // hosts the corpus is generated on), not the consensus-layer
        // `BigEndianTxIn` that a node's tables file uses.
        let (key, n) = cbor_utils::decode_bytes(&data[off..])?;
        off += n;
        let txin =
            crate::mempack::decode_mempack_txin(key, crate::mempack::TxIxEndianness::Little)?;
        let (txout, n) = cbor_utils::decode_bytes(&data[off..])?;
        off += n;
        entries.push(HaskellUtxoEntry {
            txid: txin.txid,
            txix: u64::from(txin.txix),
            txout_mempack: txout.to_vec(),
        });
    }
    off += reader.finish(&data[off..])?;

    Ok((entries, off))
}

/// Decode a bare `LedgerState` (no HFC telescope, no `ExtLedgerState` wrapper)
/// carrying its UTxO inline, as dumped by the cardano-ledger ImpSpec harness for
/// the LEDGER rule. Requires the input to be consumed exactly.
pub fn decode_bare_ledger_state(
    data: &[u8],
    era: Era,
) -> Result<HaskellBareLedgerState, SerializationError> {
    let (ls, _, n) = decode_ledger_state_core(data, era, true)?;
    if n != data.len() {
        return Err(SerializationError::CborDecode(format!(
            "bare LedgerState: {} trailing byte(s)",
            data.len() - n
        )));
    }
    Ok(ls)
}

/// Decode a bare `NewEpochState` (no HFC telescope, no `ExtLedgerState`
/// wrapper) carrying its UTxO inline, as dumped by the cardano-ledger ImpSpec
/// harness for the NEWEPOCH rule. Requires the input to be consumed exactly.
///
/// This is the same decoder [`decode_state_file`] runs on the telescope's
/// payload; only the UTxO handling differs (see [`decode_new_epoch_state_core`]).
pub fn decode_bare_new_epoch_state(
    data: &[u8],
    era: Era,
) -> Result<(HaskellNewEpochState, Vec<HaskellUtxoEntry>), SerializationError> {
    let DecodedEpochState {
        state: nes,
        utxo,
        length: n,
        ..
    } = decode_new_epoch_state_core(data, era, true)?;
    if n != data.len() {
        return Err(SerializationError::CborDecode(format!(
            "bare NewEpochState: {} trailing byte(s)",
            data.len() - n
        )));
    }
    Ok((nes, utxo))
}

/// Decode the HeaderState telescope and extract PraosState.
///
/// ```text
/// HeaderState = array(2) [
///   WithOrigin(AnnTip),           // skip
///   HFC_Consensus_Telescope       // navigate to last element → PraosState
/// ]
/// ```
fn decode_header_state(
    data: &[u8],
    layout: FileLayout,
) -> Result<(HaskellPraosState, usize), SerializationError> {
    let mut off = 0;

    let (hs_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if hs_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "HeaderState: expected array(2), got array({hs_len})"
        )));
    }

    // [0] WithOrigin(AnnTip) — skip entirely
    off += skip_cbor_value(&data[off..])?;

    // [1] HFC consensus telescope: array(N) [past_eras..., current_era]
    let (tele_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if tele_len < 1 {
        return Err(SerializationError::CborDecode(
            "consensus telescope: empty array".into(),
        ));
    }

    // Skip past eras (0..N-2): each is array(2) [bound, bound].
    for i in 0..tele_len - 1 {
        let (past_len, n) = decode_array_len(&data[off..])?;
        off += n;
        if past_len != 2 {
            return Err(SerializationError::CborDecode(format!(
                "consensus telescope past era {i}: expected array(2), got array({past_len})"
            )));
        }
        off += skip_cbor_value(&data[off..])?;
        off += skip_cbor_value(&data[off..])?;
    }

    // Current era (last): array(2) [bound, PraosState_versioned]
    let (cur_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if cur_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "consensus telescope current era: expected array(2), got array({cur_len})"
        )));
    }
    // Skip start_bound.
    off += skip_cbor_value(&data[off..])?;

    // Decode PraosState.
    let (praos, n) = match layout {
        FileLayout::V1 => decode_praos_state(&data[off..])?,
        FileLayout::V3 => praos::decode_unversioned_praos_state(&data[off..])?,
    };
    off += n;

    Ok((praos, off))
}

/// Decode a `BlocksMade` map: `map(bytes(28) → uint)`.
///
/// Supports both definite-length and indefinite-length CBOR maps (the Haskell
/// node emits indefinite-length maps for BlocksMade).
fn decode_blocks_made_map(
    data: &[u8],
) -> Result<(HashMap<Hash28, u64>, usize), SerializationError> {
    let mut off = 0;
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;

    let mut map = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (hash, n) = decode_hash28(&data[off..])?;
        off += n;
        let (blocks, n) = decode_uint(&data[off..])?;
        off += n;
        map.insert(hash, blocks);
    }
    off += reader.finish(&data[off..])?;

    Ok((map, off))
}

/// Credential-keyed coin map used by instant stake.
type CredentialCoinMap = HashMap<(u8, Hash28), u64>;

/// Decode the `InstantStake` map: `map(credential → uint)`.
///
/// Credential = `array(2) [tag, bytes(28)]`.
/// Supports both definite-length and indefinite-length CBOR maps.
fn decode_instant_stake_map(data: &[u8]) -> Result<(CredentialCoinMap, usize), SerializationError> {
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

/// Decode `PoolDistr = array(2) [map(bytes(28) → IndividualPoolStake), total_stake]`.
///
/// IndividualPoolStake = `array(3) [rational, compact_coin, vrf_hash]`.
/// Number of `LogWeight`s in a `Likelihood`.
///
/// ```haskell
/// samplePositions = (\x -> (x + 0.5) / 100.0) <$> StrictSeq.fromList [0.0 .. 99.0]
/// ```
///
/// A compile-time constant upstream, so any other count means the format
/// changed. Duplicated here rather than imported because `dugite-serialization`
/// sits BELOW `dugite-ledger` in the dependency flow; the ledger's
/// `state::non_myopic::SAMPLE_SIZE` is the same number and
/// `nonmyopic_sample_size_agrees_with_the_ledger` pins them together.
pub const LIKELIHOOD_SAMPLE_SIZE: usize = 100;

/// Decode one `Likelihood` — an array of [`LIKELIHOOD_SAMPLE_SIZE`] CBOR
/// float32 `LogWeight`s.
///
/// Accepts both framings. cardano-ledger-binary's `variableListLenEncoding`
/// emits INDEFINITE (`0x9f … 0xff`) above 23 elements, so a real node always
/// sends indefinite here (#938) — but a definite `0x98 0x64` is still
/// well-formed CBOR for the same value and there is no reason to refuse it on
/// the way IN. The encoder side is strict; the decoder is liberal, in that
/// order.
fn decode_likelihood(data: &[u8]) -> Result<(Vec<f32>, usize), SerializationError> {
    let mut off = 0;
    let (declared, n) = cbor_utils::decode_array_len_or_indef(&data[off..])?;
    off += n;

    if let Some(len) = declared {
        // Bound the allocation before reserving — audit #548 pattern #5.
        cbor_utils::bounded_alloc_capacity(len, LIKELIHOOD_SAMPLE_SIZE, data.len() - off)?;
    }

    let mut weights: Vec<f32> = Vec::with_capacity(LIKELIHOOD_SAMPLE_SIZE);
    match declared {
        Some(len) => {
            for _ in 0..len {
                let (w, n) = cbor_utils::decode_float32(&data[off..])?;
                off += n;
                weights.push(w);
            }
        }
        None => loop {
            if off >= data.len() {
                return Err(SerializationError::CborDecode(
                    "Likelihood: unterminated indefinite array".into(),
                ));
            }
            if data[off] == 0xff {
                off += 1;
                break;
            }
            if weights.len() == LIKELIHOOD_SAMPLE_SIZE {
                return Err(SerializationError::CborDecode(format!(
                    "Likelihood: more than {LIKELIHOOD_SAMPLE_SIZE} log-weights"
                )));
            }
            let (w, n) = cbor_utils::decode_float32(&data[off..])?;
            off += n;
            weights.push(w);
        },
    }

    // Reject rather than pad or truncate. This value is a decayed accumulator
    // that no later computation can repair, and a wrong-length Likelihood means
    // the upstream format moved — in which case silently accepting it would
    // hand the ledger a record cardano-node could never have produced.
    if weights.len() != LIKELIHOOD_SAMPLE_SIZE {
        return Err(SerializationError::CborDecode(format!(
            "Likelihood: expected {LIKELIHOOD_SAMPLE_SIZE} log-weights, got {}",
            weights.len()
        )));
    }

    Ok((weights, off))
}

/// Decode a map from pool id to `Likelihood`.
fn decode_likelihoods(
    data: &[u8],
) -> Result<(HashMap<Hash28, Vec<f32>>, usize), SerializationError> {
    let (mut reader, mut off) = MapReader::new(data)?;
    let mut likelihoods = HashMap::new();
    while reader.has_next(&data[off..])? {
        let (pool_id, n) = decode_hash28(&data[off..])?;
        off += n;
        let (weights, n) = decode_likelihood(&data[off..])?;
        off += n;
        likelihoods.insert(pool_id, weights);
    }
    off += reader.finish(&data[off..])?;
    Ok((likelihoods, off))
}

/// Decode `NonMyopic = array(2) [likelihoodsNM, rewardPotNM]`.
///
/// ```haskell
/// instance EncCBOR NonMyopic where
///   encCBOR nm@(NonMyopic _ _) =
///     let NonMyopic {likelihoodsNM, rewardPotNM} = nm
///      in encodeListLen 2 <> encCBOR likelihoodsNM <> encCBOR rewardPotNM
/// ```
fn decode_nonmyopic(data: &[u8]) -> Result<(HaskellNonMyopic, usize), SerializationError> {
    let mut off = 0;
    let (len, n) = decode_array_len(&data[off..])?;
    off += n;
    if len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "NonMyopic: expected array(2), got array({len})"
        )));
    }

    let (likelihoods, n) = decode_likelihoods(&data[off..])?;
    off += n;

    let (reward_pot, n) = decode_uint(&data[off..])?;
    off += n;

    Ok((
        HaskellNonMyopic {
            likelihoods,
            reward_pot,
        },
        off,
    ))
}

fn decode_pool_distr(
    data: &[u8],
) -> Result<(HashMap<Hash28, HaskellPoolDistrEntry>, u64, usize), SerializationError> {
    let mut off = 0;

    let (pd_len, n) = decode_array_len(&data[off..])?;
    off += n;
    if pd_len != 2 {
        return Err(SerializationError::CborDecode(format!(
            "PoolDistr: expected array(2), got array({pd_len})"
        )));
    }

    // The map of pool distributions.
    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;

    let mut map = HashMap::with_capacity(reader.size_hint());
    while reader.has_next(&data[off..])? {
        let (pool_id, n) = decode_hash28(&data[off..])?;
        off += n;

        // IndividualPoolStake = array(3) [rational, compact_coin, vrf_hash]
        let (ips_len, n) = decode_array_len(&data[off..])?;
        off += n;
        if ips_len != 3 {
            return Err(SerializationError::CborDecode(format!(
                "IndividualPoolStake: expected array(3), got array({ips_len})"
            )));
        }

        let ((num, den), n) = decode_rational(&data[off..])?;
        off += n;
        let (coin, n) = decode_uint(&data[off..])?;
        off += n;
        let (vrf_hash, n) = decode_hash32(&data[off..])?;
        off += n;

        map.insert(
            pool_id,
            HaskellPoolDistrEntry {
                stake_ratio_num: num,
                stake_ratio_den: den,
                stake_coin: coin,
                vrf_hash,
            },
        );
    }
    off += reader.finish(&data[off..])?;

    // total_stake: uint
    let (total_stake, n) = decode_uint(&data[off..])?;
    off += n;

    Ok((map, total_stake, off))
}

#[cfg(test)]
mod tests;

// ═══════════════════════════════════════════════════════════════════════════════
// Test helpers (exposed for downstream crate tests)
// ═══════════════════════════════════════════════════════════════════════════════

/// Construct a minimal [`HaskellLedgerState`] with the supplied current and
/// previous protocol parameters, all other fields zero/empty.
///
/// Intended for downstream crate tests that need to validate
/// `LedgerState::from_haskell_snapshot()` propagation of PParams without
/// committing a large CBOR fixture.  See dugite issue #335.
pub fn minimal_haskell_state_for_test(
    cur_pparams: dugite_primitives::protocol_params::ProtocolParameters,
    prev_pparams: dugite_primitives::protocol_params::ProtocolParameters,
) -> HaskellLedgerState {
    let empty_snap = || HaskellSnapShot {
        stake: HashMap::new(),
        delegations: HashMap::new(),
        pool_params: HashMap::new(),
    };
    let snapshots = HaskellSnapShots {
        mark: empty_snap(),
        set: empty_snap(),
        go: empty_snap(),
        fee: 0,
        ..Default::default()
    };
    let gov_state = HaskellGovState {
        // `Proposals` with no roots and no actions: array(2)[array(4)[[],[],[],[]], []].
        proposals_raw: vec![0x82, 0x84, 0x80, 0x80, 0x80, 0x80, 0x80],
        committee_raw: None,
        constitution: None,
        cur_pparams: cur_pparams.clone(),
        prev_pparams: prev_pparams.clone(),
        future_pparams_tag: 0,
        future_pparams: None,
        drep_pulsing_raw: Vec::new(),
        drep_pulsing: None,
    };
    let cert_state = HaskellCertState {
        vstate: HaskellVState {
            dreps: HashMap::new(),
            committee_state: HashMap::new(),
            dormant_epochs: 0,
        },
        pstate: HaskellPState {
            vrf_key_hashes: HashMap::new(),
            stake_pools: HashMap::new(),
            future_pool_params: HashMap::new(),
            retirements: HashMap::new(),
            bls_key_hashes: Default::default(),
        },
        dstate: HaskellDState {
            accounts: HashMap::new(),
            future_gen_delegs: HashMap::new(),
            genesis_delegates: HashMap::new(),
            i_rewards_reserves: HashMap::new(),
            i_rewards_treasury: HashMap::new(),
            delta_reserves: 0,
            delta_treasury: 0,
        },
    };
    let new_epoch_state = HaskellNewEpochState {
        epoch: EpochNo(0),
        blocks_made_prev: HashMap::new(),
        blocks_made_cur: HashMap::new(),
        treasury: 0,
        reserves: 0,
        cur_pparams,
        prev_pparams,
        deposited: 0,
        fees: 0,
        donation: 0,
        cert_state,
        snapshots,
        pool_distr: HashMap::new(),
        pool_distr_total_stake: 0,
        gov_state,
        instant_stake: HashMap::new(),
        non_myopic: HaskellNonMyopic::default(),
        reward_update: None,
        skipped_utxo_entries: 0,
    };
    let praos_state = HaskellPraosState {
        last_slot: None,
        opcert_counters: HashMap::new(),
        evolving_nonce: Hash32::ZERO,
        candidate_nonce: Hash32::ZERO,
        epoch_nonce: Hash32::ZERO,
        previous_epoch_nonce: Hash32::ZERO,
        lab_nonce: Hash32::ZERO,
        last_epoch_block_nonce: Hash32::ZERO,
        leios_announcement: None,
    };
    HaskellLedgerState {
        blocks_after_voting: None,
        tables_layout: MultiAssetLayout::default(),
        last_tick_slot: None,
        last_eb_announcement: None,
        tip_slot: SlotNo(0),
        tip_block_no: 0,
        tip_hash: Hash32::ZERO,
        epoch: EpochNo(0),
        era: Era::Conway,
        era_starts: Vec::new(),
        new_epoch_state,
        praos_state,
    }
}
