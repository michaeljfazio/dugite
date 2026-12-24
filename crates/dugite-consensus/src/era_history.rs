//! HFC (Hard Fork Combinator) era history state machine.
//!
//! Tracks era boundaries with exact slot/epoch/time arithmetic, following the
//! Haskell `Ouroboros.Consensus.HardFork.History.Summary` model.
//!
//! The `EraHistory` is initialized from genesis configs and extended during sync
//! as era transitions are detected in the block stream. It provides:
//! - Slot-to-wallclock and wallclock-to-slot conversions across all eras
//! - Slot-to-epoch and epoch-to-first-slot lookups across era boundaries
//! - N2C `GetEraSummaries` / `GetInterpreter` export
//!
//! All post-Byron eras share the same `EraParams` (epoch_size, slot_length, safe_zone)
//! derived from the Shelley genesis config, matching the Haskell implementation.

use dugite_primitives::era::Era;
use dugite_primitives::time::{EpochNo, SlotNo, SystemStart};
use serde::{Deserialize, Serialize};
use std::fmt;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Returned when a query references a slot/time beyond the safe prediction
/// horizon of the known era history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastHorizonError {
    pub msg: String,
}

impl fmt::Display for PastHorizonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PastHorizon: {}", self.msg)
    }
}

impl std::error::Error for PastHorizonError {}

/// A slot found for a wall-clock time: Haskell's `wallclockToSlot` result
/// `(slot, timeSpentInSlot, timeLeftInSlot)` (`History/Qry.hs` L606-617).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotAtTime {
    pub slot: SlotNo,
    /// Picoseconds since the slot began.
    pub time_in_slot_pico: u128,
    /// Picoseconds until the next slot begins: the slot length minus
    /// `time_in_slot_pico`. NOT derived by converting `slot + 1` back, which
    /// has no answer for the last slot before the horizon.
    pub time_left_pico: u128,
}

/// The era summary a ledger tip gives: eras with their ends, the last one ended
/// at the safe-zone horizon (Haskell `HardFork.History.Summary`, as
/// `hardForkSummary` builds it from a ledger state). Built by
/// [`EraHistory::summary_at_tip`]; the clock queries it, and a time at or past
/// its last era's end has no slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    entries: Vec<EraSummaryEntry>,
}

impl Summary {
    /// The summary's eras.
    pub fn entries(&self) -> &[EraSummaryEntry] {
        &self.entries
    }

    /// The end of the last era: the horizon. `None` when that era is unbounded.
    pub fn horizon(&self) -> Option<&Bound> {
        self.entries.last().and_then(|e| e.end.as_ref())
    }

    /// Haskell `wallclockToSlot` (`History/Qry.hs` L606-617, L768-774): the slot
    /// `time` falls in. A slot is known iff its start is strictly before the
    /// containing era's end (`ERelToAbsSlot` / `ESlotLength` guards, L330-336,
    /// L425-429), so `time == horizon` is already past it.
    ///
    /// `Err` when `time` is before the system start or past the horizon.
    pub fn wallclock_to_slot(
        &self,
        time: chrono::DateTime<chrono::Utc>,
        system_start: &SystemStart,
    ) -> Result<SlotAtTime, PastHorizonError> {
        let elapsed = time.signed_duration_since(system_start.utc_time);
        if elapsed < chrono::Duration::zero() {
            return Err(PastHorizonError {
                msg: "time is before system start".into(),
            });
        }
        // Exact picoseconds since the system start (see `EraHistory::wallclock_to_slot`).
        let elapsed_pico = elapsed.num_seconds() as u128 * 1_000_000_000_000
            + elapsed.subsec_nanos() as u128 * 1_000;
        let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.contains_time_pico(elapsed_pico))
        else {
            return Err(PastHorizonError {
                msg: format!("time {elapsed_pico} pico is past the horizon"),
            });
        };
        let pico_per_slot = entry.params.slot_length_ms as u128 * 1_000_000_000;
        if pico_per_slot == 0 {
            return Err(PastHorizonError {
                msg: "slot_length_ms is zero".into(),
            });
        }
        let into_era = elapsed_pico - entry.start.time_pico;
        let time_in_slot_pico = into_era % pico_per_slot;
        Ok(SlotAtTime {
            slot: SlotNo(entry.start.slot + (into_era / pico_per_slot) as u64),
            time_in_slot_pico,
            time_left_pico: pico_per_slot - time_in_slot_pico,
        })
    }

    /// Haskell `slotToWallclock` (`History/Qry.hs` L622-624, L776-780): when
    /// `slot` begins. A slot is known iff it lies strictly before its era's end
    /// (the `ESlotLength` guard, L425-429), so the horizon's own slot is not.
    pub fn slot_to_wallclock(
        &self,
        slot: SlotNo,
        system_start: &SystemStart,
    ) -> Result<chrono::DateTime<chrono::Utc>, PastHorizonError> {
        let past = || PastHorizonError {
            msg: format!("slot {} is past the horizon", slot.0),
        };
        let entry = self
            .entries
            .iter()
            .find(|e| e.contains_slot(slot.0))
            .ok_or_else(past)?;
        let into_era = u128::from(slot.0 - entry.start.slot)
            * u128::from(entry.params.slot_length_ms)
            * 1_000_000_000;
        pico_to_utc(entry.start.time_pico + into_era, system_start).ok_or_else(past)
    }
}

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

/// Per-era parameters (immutable within an era).
/// Mirrors Haskell's `EraParams` from `Ouroboros.Consensus.HardFork.History`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraParams {
    /// Slots per epoch.
    pub epoch_size: u64,
    /// Milliseconds per slot.
    pub slot_length_ms: u64,
    /// Number of slots past the era end bound where predictions are still valid.
    /// Byron uses `2 * k`, Shelley+ uses `ceil(3 * k / active_slots_coeff)`
    /// (Haskell `computeStabilityWindow`).
    pub safe_zone: u64,
    /// Genesis window `sgen` for the Ouroboros Genesis density comparison
    /// (Haskell `EraParams.eraGenesisWin`).
    ///
    /// Byron: `2 * k` (`byronEraParams`). Shelley-based eras:
    /// `ceil(3 * k / active_slots_coeff)` — the stability window
    /// (`shelleyEraParams` / `computeStabilityWindow`).
    ///
    /// Defaulted on deserialization so pre-existing serialized forms
    /// without the field still decode (value 0 = "unknown"; callers that
    /// need a real window must rebuild from genesis).
    #[serde(default)]
    pub genesis_window: u64,
}

/// A bound marking where an era starts or ends.
/// Mirrors Haskell's `Bound` from `Ouroboros.Consensus.HardFork.History`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bound {
    /// Picoseconds relative to system start.
    /// 1 second = 1_000_000_000_000 picoseconds.
    pub time_pico: u128,
    /// Absolute slot number.
    pub slot: u64,
    /// Absolute epoch number.
    pub epoch: u64,
}

impl Bound {
    /// The origin bound (time=0, slot=0, epoch=0).
    pub fn origin() -> Self {
        Self {
            time_pico: 0,
            slot: 0,
            epoch: 0,
        }
    }
}

/// One entry in the era history.
/// Mirrors Haskell's `EraSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraSummaryEntry {
    /// Which Cardano era this entry represents.
    pub era: Era,
    /// Inclusive start bound.
    pub start: Bound,
    /// Exclusive end bound. `None` means this is the current (open) era.
    pub end: Option<Bound>,
    /// Era-specific parameters.
    pub params: EraParams,
}

impl EraSummaryEntry {
    /// Whether this era entry contains the given slot.
    /// An open era (end=None) contains all slots >= start.slot.
    fn contains_slot(&self, slot: u64) -> bool {
        if slot < self.start.slot {
            return false;
        }
        match &self.end {
            Some(end) => slot < end.slot,
            None => true,
        }
    }

    /// Whether this era entry contains the given epoch.
    fn contains_epoch(&self, epoch: u64) -> bool {
        if epoch < self.start.epoch {
            return false;
        }
        match &self.end {
            Some(end) => epoch < end.epoch,
            None => true,
        }
    }

    /// Whether the given time (pico from system start) falls within this era.
    fn contains_time_pico(&self, time_pico: u128) -> bool {
        if time_pico < self.start.time_pico {
            return false;
        }
        match &self.end {
            Some(end) => time_pico < end.time_pico,
            None => true,
        }
    }

    /// The exclusive end of an era with a standard safe zone, counting the safe
    /// zone from `from_slot`: the first epoch boundary at or after
    /// `from_slot + safe_zone` (Haskell `applySafeZone`, `HardFork/Combinator/
    /// State/Infra.hs` L291-300: `mkUpperBound params start . slotToEpochBound
    /// params start . addSlots safeFromTip`; `slotToEpochBound`, `History/
    /// Summary.hs` L164-171, rounds a partial epoch UP).
    ///
    /// `None` for `safe_zone == 0`, which dugite treats as an unbounded era
    /// (`UnsafeIndefiniteSafeZone`), and for a bound that does not fit in `u64`.
    fn safe_zone_end(&self, from_slot: u64) -> Option<Bound> {
        let safe_zone = self.params.safe_zone;
        let epoch_size = self.params.epoch_size;
        if safe_zone == 0 || epoch_size == 0 {
            return None;
        }
        let slots = from_slot
            .saturating_add(safe_zone)
            .saturating_sub(self.start.slot);
        let epochs = slots / epoch_size + u64::from(!slots.is_multiple_of(epoch_size));
        self.compute_end_bound(self.start.epoch.checked_add(epochs)?)
            .ok()
    }

    /// Compute the end bound for this era at the given transition epoch.
    ///
    /// Errors when `transition_epoch < self.start.epoch` (an era cannot end
    /// before it starts: Haskell's `mkUpperBound` takes a non-negative epoch
    /// count) or when the bound does not fit in `u64`. This is a real error in
    /// every build profile: a release build used to wrap (#1238).
    fn compute_end_bound(&self, transition_epoch: u64) -> Result<Bound, InvalidTransition> {
        let invalid = |reason: &'static str| InvalidTransition {
            era: self.era,
            start_epoch: self.start.epoch,
            transition_epoch,
            reason,
        };
        let epochs_in_era = transition_epoch
            .checked_sub(self.start.epoch)
            .ok_or_else(|| invalid("transition epoch precedes the era's start epoch"))?;
        let slots_in_era = epochs_in_era
            .checked_mul(self.params.epoch_size)
            .ok_or_else(|| invalid("slot count overflows"))?;
        let end_slot = self
            .start
            .slot
            .checked_add(slots_in_era)
            .ok_or_else(|| invalid("end slot overflows"))?;
        let time_delta_pico = (slots_in_era as u128)
            .checked_mul(self.params.slot_length_ms as u128 * 1_000_000_000)
            .ok_or_else(|| invalid("end time overflows"))?;
        let end_time_pico = self
            .start
            .time_pico
            .checked_add(time_delta_pico)
            .ok_or_else(|| invalid("end time overflows"))?;
        Ok(Bound {
            time_pico: end_time_pico,
            slot: end_slot,
            epoch: transition_epoch,
        })
    }
}

/// An era transition that cannot be recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTransition {
    pub era: Era,
    pub start_epoch: u64,
    pub transition_epoch: u64,
    pub reason: &'static str,
}

impl fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot end {:?} (starts at epoch {}) at epoch {}: {}",
            self.era, self.start_epoch, self.transition_epoch, self.reason
        )
    }
}

impl std::error::Error for InvalidTransition {}

// ---------------------------------------------------------------------------
// EraHistory state machine
// ---------------------------------------------------------------------------

/// The era history state machine tracking all known era boundaries.
///
/// Invariants:
/// - `entries` is non-empty and ordered by era (ascending).
/// - Each entry's start bound equals the previous entry's end bound.
/// - Exactly the last entry is open (end=None); all prior entries are closed.
///
/// Mirrors Haskell's `Summary` from `Ouroboros.Consensus.HardFork.History`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EraHistory {
    entries: Vec<EraSummaryEntry>,
}

impl EraHistory {
    /// Construct a new era history from Byron and Shelley genesis parameters.
    ///
    /// - `byron_params`: Byron-era parameters (epoch_size = 10*k for mainnet,
    ///   slot_length_ms = 20000 for mainnet / 1000 for testnets). Its
    ///   `genesis_window` must be `2 * k` (Haskell `byronEraParams`).
    /// - `shelley_params`: Shelley-era parameters from genesis. Its
    ///   `genesis_window` must be `ceil(3k/f)` (Haskell `shelleyEraParams`).
    /// - `shelley_transition_epoch`: The epoch at which the Byron→Shelley hard fork
    ///   occurred. For testnets with instant transitions, this is 0.
    ///
    /// Creates a Byron entry (closed at `shelley_transition_epoch`) followed by an
    /// open Shelley entry. For networks with `shelley_transition_epoch == 0`, Byron
    /// has zero width (start == end at origin).
    ///
    /// Panics if the Byron era's end does not fit in `u64` slots: the caller checks an
    /// epoch that comes from a configuration first.
    pub fn from_genesis(
        byron_params: EraParams,
        shelley_params: EraParams,
        shelley_transition_epoch: u64,
    ) -> Self {
        let mut byron = EraSummaryEntry {
            era: Era::Byron,
            start: Bound::origin(),
            end: None,
            params: byron_params,
        };
        // For instant transitions (epoch 0) this equals the origin, producing a
        // zero-width Byron era.
        let shelley_start = byron
            .compute_end_bound(shelley_transition_epoch)
            .expect("the end of the Byron era fits in u64 slots");
        byron.end = Some(shelley_start.clone());

        Self {
            entries: vec![
                byron,
                EraSummaryEntry {
                    era: Era::Shelley,
                    start: shelley_start,
                    end: None, // open era
                    params: shelley_params,
                },
            ],
        }
    }

    /// Record an era transition, closing the current (last) era and opening a new one.
    ///
    /// - `new_era`: The era that begins at `transition_epoch`.
    /// - `transition_epoch`: The epoch at which the new era starts.
    ///
    /// The new era inherits the same `EraParams` as the current era (all Shelley+
    /// eras share epoch_size, slot_length, safe_zone from Shelley genesis).
    ///
    /// Panics if the entries are empty (invariant: always non-empty).
    pub fn record_era_transition(
        &mut self,
        new_era: Era,
        transition_epoch: u64,
    ) -> Result<(), InvalidTransition> {
        let current = self
            .entries
            .last_mut()
            .expect("EraHistory must be non-empty");

        // Compute the end bound for the current era. Nothing is mutated on error.
        let end_bound = current.compute_end_bound(transition_epoch)?;

        // Close the current era.
        current.end = Some(end_bound.clone());

        // The new era starts where the old one ended and inherits the same params
        // (all Shelley-based eras share epoch_size, slot_length, safe_zone and
        // genesis_window — Haskell builds every post-Shelley era from the same
        // `shelleyEraParams`).
        let new_params = current.params.clone();
        self.entries.push(EraSummaryEntry {
            era: new_era,
            start: end_bound,
            end: None,
            params: new_params,
        });
        Ok(())
    }

    /// This history as it was when the ledger was in `era`: the eras after it, which had not
    /// begun, are gone, and the last one left is open again.
    ///
    /// The Byron and the Shelley entry stay in any case: every history starts with both
    /// ([`Self::from_genesis`]).
    pub fn up_to(mut self, era: Era) -> Self {
        let before = self.entries.len();
        let mut index = 0;
        self.entries.retain(|entry| {
            index += 1;
            index <= 2 || entry.era <= era
        });
        if self.entries.len() < before {
            if let Some(last) = self.entries.last_mut() {
                last.end = None;
            }
        }
        self
    }

    /// The start epoch of the current (last, open) era.
    pub fn current_era_start_epoch(&self) -> u64 {
        self.entries
            .last()
            .expect("EraHistory must be non-empty")
            .start
            .epoch
    }

    /// The current (last, open) era.
    pub fn current_era(&self) -> Era {
        self.entries
            .last()
            .expect("EraHistory must be non-empty")
            .era
    }

    /// All entries in the era history.
    pub fn entries(&self) -> &[EraSummaryEntry] {
        &self.entries
    }

    /// Number of eras in the history.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the history is empty (should never be true by invariant).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    // -----------------------------------------------------------------------
    // Slot ↔ time conversions
    // -----------------------------------------------------------------------

    /// Convert an absolute slot number to wall-clock time.
    ///
    /// `Err` for a slot no era holds, and for one whose time no clock can show: the
    /// last era has no end here.
    pub fn slot_to_wallclock(
        &self,
        slot: SlotNo,
        system_start: &SystemStart,
    ) -> Result<chrono::DateTime<chrono::Utc>, PastHorizonError> {
        let entry = self.find_era_for_slot(slot.0)?;
        let slots_into_era = slot.0 - entry.start.slot;
        let time_delta_pico =
            slots_into_era as u128 * entry.params.slot_length_ms as u128 * 1_000_000_000;
        let relative_pico = entry.start.time_pico + time_delta_pico;

        pico_to_utc(relative_pico, system_start).ok_or_else(|| PastHorizonError {
            msg: format!("the time of slot {} is out of range", slot.0),
        })
    }

    /// Convert a wall-clock time to an absolute slot number.
    ///
    /// Returns `Err(PastHorizonError)` if the time is before system start or
    /// beyond the safe prediction horizon.
    pub fn wallclock_to_slot(
        &self,
        time: chrono::DateTime<chrono::Utc>,
        system_start: &SystemStart,
    ) -> Result<SlotNo, PastHorizonError> {
        let elapsed = time.signed_duration_since(system_start.utc_time);
        if elapsed < chrono::Duration::zero() {
            return Err(PastHorizonError {
                msg: "time is before system start".into(),
            });
        }

        // Elapsed picoseconds since system start, EXACTLY: whole seconds plus
        // the nanosecond part. The system start may carry a sub-second part and
        // a slot boundary lies on it, so a millisecond floor here would place a
        // time up to a millisecond short of a boundary in the slot before it.
        let elapsed_pico = elapsed.num_seconds() as u128 * 1_000_000_000_000
            + elapsed.subsec_nanos() as u128 * 1_000;

        let entry = self.find_era_for_time_pico(elapsed_pico)?;
        let time_into_era_pico = elapsed_pico - entry.start.time_pico;
        let ms_per_slot = entry.params.slot_length_ms as u128;
        if ms_per_slot == 0 {
            return Err(PastHorizonError {
                msg: "slot_length_ms is zero".into(),
            });
        }
        let pico_per_slot = ms_per_slot * 1_000_000_000;
        let slots_into_era = time_into_era_pico / pico_per_slot;

        Ok(SlotNo(entry.start.slot + slots_into_era as u64))
    }

    // -----------------------------------------------------------------------
    // Slot ↔ epoch conversions
    // -----------------------------------------------------------------------

    /// Convert a slot to its epoch and the slot offset within that epoch.
    pub fn slot_to_epoch(&self, slot: SlotNo) -> Result<(EpochNo, u64), PastHorizonError> {
        let entry = self.find_era_for_slot(slot.0)?;
        let slots_into_era = slot.0 - entry.start.slot;
        let epoch_offset = slots_into_era / entry.params.epoch_size;
        let slot_in_epoch = slots_into_era % entry.params.epoch_size;
        Ok((EpochNo(entry.start.epoch + epoch_offset), slot_in_epoch))
    }

    /// Return the first slot of the given epoch.
    pub fn epoch_first_slot(&self, epoch: EpochNo) -> Result<SlotNo, PastHorizonError> {
        let entry = self.find_era_for_epoch(epoch.0)?;
        let epochs_into_era = epoch.0 - entry.start.epoch;
        let slot = entry.start.slot + epochs_into_era * entry.params.epoch_size;
        Ok(SlotNo(slot))
    }

    /// Return the epoch size (slots per epoch) for the given epoch.
    pub fn epoch_size(&self, epoch: EpochNo) -> Result<u64, PastHorizonError> {
        let entry = self.find_era_for_epoch(epoch.0)?;
        Ok(entry.params.epoch_size)
    }

    /// Return the slot length (milliseconds) for the given epoch's era.
    ///
    /// Era-dependent: Byron mainnet slots are 20 000 ms, Shelley-onwards slots
    /// are 1 000 ms.  Used to translate a slot count into wall-clock time
    /// correctly across the Byron/Shelley boundary.
    pub fn epoch_slot_length_ms(&self, epoch: EpochNo) -> Result<u64, PastHorizonError> {
        let entry = self.find_era_for_epoch(epoch.0)?;
        Ok(entry.params.slot_length_ms)
    }

    /// Compute the safe-zone horizon slot — the exclusive upper bound past
    /// which slot-to-time translation throws `PastHorizon` in Haskell.
    ///
    /// Mirrors the Haskell formula in `Ouroboros.Consensus.HardFork.History
    /// .Summary.summarize` for the last (open) era:
    ///
    /// ```haskell
    /// hi = case eraSafeZone of
    ///   UnsafeIndefiniteSafeZone -> EraUnbounded
    ///   StandardSafeZone safeFromTip ->
    ///     EraEnd
    ///       . mkUpperBound params lo
    ///       . slotToEpochBound params lo
    ///       . addSlots safeFromTip
    ///       $ max (next ledgerTip) (boundSlot lo)
    /// ```
    ///
    /// The dugite translation:
    ///
    /// ```text
    /// anchor    = max(ledger_tip_slot + 1, era_start_slot)
    /// raw_hi    = anchor + safe_zone_slots
    /// (q, r)    = (raw_hi - era_start_slot) divMod epoch_size
    /// hi_epoch  = era_start_epoch + if r == 0 { q } else { q + 1 }
    /// horizon   = era_start_slot + (hi_epoch - era_start_epoch) * epoch_size
    /// ```
    ///
    /// A slot `s` is **past horizon** iff `s >= horizon` (strict less-than
    /// is translatable). This matches Haskell `guard $ p b` where
    /// `p = \end -> absSlot < boundSlot end`.
    ///
    /// Returns `None` only when `safe_zone == 0` (which we treat as
    /// "unbounded — no horizon enforcement"). Returns `Some(horizon_slot)`
    /// otherwise. The horizon for an era already-closed by a hard fork is
    /// the era's explicit end bound (callers that want post-tip horizon
    /// for the OPEN era should pass the latest ledger tip).
    ///
    /// Permalink reference (Haskell):
    /// https://github.com/IntersectMBO/ouroboros-consensus/blob/main/ouroboros-consensus/src/ouroboros-consensus/Ouroboros/Consensus/HardFork/History/Summary.hs#L331
    pub fn safe_zone_horizon_slot(&self, ledger_tip: SlotNo) -> Option<u64> {
        // Look up the era containing `ledger_tip` (or fall back to the
        // current/open era when the tip is in a previously-closed era
        // and we're computing for what comes next).
        let entry = match self.find_era_for_slot(ledger_tip.0) {
            Ok(e) => e,
            Err(_) => self.entries.last()?,
        };
        let anchor = std::cmp::max(ledger_tip.0.saturating_add(1), entry.start.slot);
        entry.safe_zone_end(anchor).map(|end| end.slot)
    }

    /// Conservative **apply-time** phase-2 horizon (#733 correction 1).
    ///
    /// Haskell's apply-time horizon depends on whether the next era
    /// transition is already known to the ledger (`reconstructSummary`,
    /// `HardFork/Combinator/State/Infra.hs`):
    ///
    /// - `TransitionUnknown ledgerTip`: horizon = first epoch boundary at
    ///   or after `tip + 1 + safeZone` — [`Self::safe_zone_horizon_slot`].
    /// - `TransitionKnown E` (hard fork enacted for the next boundary,
    ///   `E = tipEpoch + 1`): the current era ends exactly at `E`, and the
    ///   NEXT era's safe zone applies **from its start**
    ///   (`applySafeZone nextParams nextStart (boundSlot nextStart)`), so
    ///   the horizon is the start of epoch `E + 1` — up to a full epoch
    ///   beyond the unknown-case bound.
    ///
    /// dugite's `EraHistory` records transitions when they happen, not one
    /// epoch ahead, so it cannot distinguish the two cases. For block
    /// FATALITY the sound choice is the MAXIMUM of the possible horizons: a
    /// slot past this bound is past every horizon Haskell could be using,
    /// so rejecting the block can never be a false fatality at a hard-fork
    /// window (mainnet ep 364–366, 506–508, and every future HF). Blocks in
    /// the gap between the actual Haskell horizon and this bound are
    /// warn-only (callers keep the trust-consensus path for them).
    ///
    /// For Shelley-based eras (`safe_zone < epoch_size`) this is simply the
    /// start of `tipEpoch + 2`. Degenerate parameter sets fall back to the
    /// unknown-case bound.
    pub fn phase2_apply_horizon_slot(&self, ledger_tip: SlotNo) -> Option<u64> {
        let unknown = self.safe_zone_horizon_slot(ledger_tip)?;
        let entry = match self.find_era_for_slot(ledger_tip.0) {
            Ok(e) => e,
            Err(_) => self.entries.last()?,
        };
        let epoch_size = entry.params.epoch_size;
        if epoch_size == 0 {
            return Some(unknown);
        }
        let era_start_slot = entry.start.slot;
        let tip_epoch_index = ledger_tip.0.saturating_sub(era_start_slot) / epoch_size;
        let known = era_start_slot
            .saturating_add(tip_epoch_index.saturating_add(2).saturating_mul(epoch_size));
        Some(unknown.max(known))
    }

    /// Genesis window `sgen` applicable at `slot`.
    ///
    /// Mirrors Haskell's `slotToGenesisWindow` HardFork-history query used by
    /// the GDD governor (`Ouroboros.Consensus.Genesis.Governor.evaluateGDD`):
    /// the window is looked up for the era containing the slot. Returns
    /// `Err(PastHorizonError)` when the slot is beyond the known era history —
    /// the GDD must SKIP its evaluation for that cycle in that case.
    pub fn genesis_window_for_slot(&self, slot: SlotNo) -> Result<u64, PastHorizonError> {
        self.find_era_for_slot(slot.0)
            .map(|entry| entry.params.genesis_window)
    }

    /// The era summary a ledger at `ledger_tip` gives (Haskell `hardForkSummary cfg
    /// ledgerState`, `Combinator/State.hs` L146-155 `reconstructSummaryLedger`,
    /// `Combinator/State/Infra.hs` L194-304 `reconstructSummary`): the open era
    /// ENDS at the safe-zone horizon, counted from the ledger tip, so a time past
    /// it has no slot (`PastHorizon`).
    ///
    /// - The tip is in the open (last) era: it ends at [`EraSummaryEntry::
    ///   safe_zone_end`] of `max(next tip, era start)`, `next Origin = 0`,
    ///   `next (NotOrigin s) = s + 1` (`TransitionUnknown`, L258-270).
    /// - The tip is in an earlier era, whose successor this history already
    ///   holds: the tip's era keeps its end, the successor is the last era and
    ///   its safe zone counts from ITS start (`TransitionKnown`, L211-235), and
    ///   later eras are not part of the summary.
    ///
    /// "Known" here means that this history has the successor. Haskell asks the ledger of
    /// the tip instead (`singleEraTransition`), and the answers differ around a fork:
    /// - Byron: this history has Shelley from the start, so its boundary is always known.
    ///   Haskell knows it when the update that ends Byron is stable.
    /// - A fork between later eras: this history has the new era from its first block on.
    ///   Haskell knows the fork before that: when the vote for it is certain, or always if
    ///   the configuration names its epoch.
    ///
    /// The slot clock differs only in when a node with an old tip says that it is too far
    /// behind to know the slot. No block is made more or less: the forge asks for a ledger
    /// view of the slot too, and has none there.
    ///
    /// The open era is bounded exactly as `EraSummaryExport`'s consumers in the
    /// N2C `GetInterpreter` answer do (`with_final_era_horizon`).
    pub fn summary_at_tip(&self, ledger_tip: Option<SlotNo>) -> Summary {
        let probe = ledger_tip.map_or(0, |s| s.0);
        let tip_idx = self
            .entries
            .iter()
            .position(|e| e.contains_slot(probe))
            .unwrap_or(self.entries.len() - 1);
        let mut entries: Vec<EraSummaryEntry> = self.entries[..=tip_idx].to_vec();
        if let Some(next) = self.entries.get(tip_idx + 1) {
            let mut next = next.clone();
            next.end = next.safe_zone_end(next.start.slot);
            entries.push(next);
        } else if let Some(last) = entries.last_mut() {
            let from = ledger_tip.map_or(0, |s| s.0.saturating_add(1));
            last.end = last.safe_zone_end(from.max(last.start.slot));
        }
        Summary { entries }
    }

    // -----------------------------------------------------------------------
    // N2C export
    // -----------------------------------------------------------------------

    /// Export the era history as a list of summaries suitable for the N2C
    /// `GetEraSummaries` / `GetInterpreter` query response.
    ///
    /// The returned struct fields match the existing `EraSummary` type in
    /// `dugite-node::n2c_query::types`.
    pub fn to_era_summary_exports(&self) -> Vec<EraSummaryExport> {
        self.entries
            .iter()
            .map(|entry| EraSummaryExport {
                era: entry.era,
                start_slot: entry.start.slot,
                start_epoch: entry.start.epoch,
                start_time_pico: entry.start.time_pico,
                end: entry.end.as_ref().map(|b| EraBoundExport {
                    slot: b.slot,
                    epoch: b.epoch,
                    time_pico: b.time_pico,
                }),
                epoch_size: entry.params.epoch_size,
                slot_length_ms: entry.params.slot_length_ms,
                safe_zone: entry.params.safe_zone,
                genesis_window: entry.params.genesis_window,
            })
            .collect()
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// Find the era entry that contains the given slot.
    fn find_era_for_slot(&self, slot: u64) -> Result<&EraSummaryEntry, PastHorizonError> {
        // Check the last (open) era first — hot path during normal operation.
        if let Some(last) = self.entries.last() {
            if last.contains_slot(slot) {
                return Ok(last);
            }
        }
        // Walk entries in order for closed eras.
        for entry in &self.entries {
            if entry.contains_slot(slot) {
                return Ok(entry);
            }
        }
        Err(PastHorizonError {
            msg: format!("slot {} is beyond the known era history", slot),
        })
    }

    /// Find the era entry that contains the given epoch.
    fn find_era_for_epoch(&self, epoch: u64) -> Result<&EraSummaryEntry, PastHorizonError> {
        if let Some(last) = self.entries.last() {
            if last.contains_epoch(epoch) {
                return Ok(last);
            }
        }
        for entry in &self.entries {
            if entry.contains_epoch(epoch) {
                return Ok(entry);
            }
        }
        Err(PastHorizonError {
            msg: format!("epoch {} is beyond the known era history", epoch),
        })
    }

    /// Find the era entry that contains the given relative time (picoseconds).
    fn find_era_for_time_pico(
        &self,
        time_pico: u128,
    ) -> Result<&EraSummaryEntry, PastHorizonError> {
        if let Some(last) = self.entries.last() {
            if last.contains_time_pico(time_pico) {
                return Ok(last);
            }
        }
        for entry in &self.entries {
            if entry.contains_time_pico(time_pico) {
                return Ok(entry);
            }
        }
        Err(PastHorizonError {
            msg: format!("time {} pico is beyond the known era history", time_pico),
        })
    }
}

// ---------------------------------------------------------------------------
// N2C export types (parallel to n2c_query::types::EraSummary / EraBound)
// ---------------------------------------------------------------------------

/// Flat export of an era summary for N2C wire format.
/// These mirror the existing types in `dugite-node::n2c_query::types`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraSummaryExport {
    /// The era this entry is.
    pub era: Era,
    pub start_slot: u64,
    pub start_epoch: u64,
    /// Picoseconds from system start (u128 to avoid overflow for mainnet Byron).
    pub start_time_pico: u128,
    pub end: Option<EraBoundExport>,
    pub epoch_size: u64,
    pub slot_length_ms: u64,
    pub safe_zone: u64,
    pub genesis_window: u64,
}

/// Flat export of an era bound for N2C wire format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraBoundExport {
    pub slot: u64,
    pub epoch: u64,
    /// Picoseconds from system start (u128 to avoid overflow for mainnet Byron).
    pub time_pico: u128,
}

// ---------------------------------------------------------------------------
// Helper: convert picoseconds from system start to UTC time
// ---------------------------------------------------------------------------

/// `None` when the time is out of the range of `DateTime`. A slot can come from a
/// peer, so this must not panic.
fn pico_to_utc(
    relative_pico: u128,
    system_start: &SystemStart,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let nanos = relative_pico / 1_000;
    let secs = i64::try_from(nanos / 1_000_000_000).ok()?;
    let since_start = chrono::Duration::new(secs, (nanos % 1_000_000_000) as u32)?;
    system_start.utc_time.checked_add_signed(since_start)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Mainnet constants
    const MAINNET_BYRON_EPOCH_SIZE: u64 = 21600;
    const MAINNET_BYRON_SLOT_MS: u64 = 20_000;
    const MAINNET_SHELLEY_EPOCH_SIZE: u64 = 432000;
    const MAINNET_SHELLEY_SLOT_MS: u64 = 1000;
    const MAINNET_K: u64 = 2160;
    const MAINNET_ACTIVE_SLOTS_COEFF: f64 = 0.05;
    const MAINNET_SHELLEY_TRANSITION_EPOCH: u64 = 208;

    /// An older ledger's history: the eras after its own are gone and its own is open again.
    #[test]
    fn up_to_an_era_forgets_what_came_after() {
        let genesis = || {
            let (byron, shelley) = (mainnet_byron_params(), mainnet_shelley_params());
            EraHistory::from_genesis(byron, shelley, MAINNET_SHELLEY_TRANSITION_EPOCH)
        };
        let mut then = genesis();
        then.record_era_transition(Era::Allegra, 236).unwrap();
        let mut now = then.clone();
        now.record_era_transition(Era::Mary, 251).unwrap();
        now.record_era_transition(Era::Alonzo, 290).unwrap();
        assert_eq!(now.clone().up_to(Era::Allegra).entries(), then.entries());
        assert_eq!(now.clone().up_to(Era::Alonzo).entries(), now.entries());
        for era in [Era::Byron, Era::Shelley] {
            assert_eq!(now.clone().up_to(era).entries(), genesis().entries());
        }
    }

    fn mainnet_byron_params() -> EraParams {
        EraParams {
            epoch_size: MAINNET_BYRON_EPOCH_SIZE,
            slot_length_ms: MAINNET_BYRON_SLOT_MS,
            safe_zone: MAINNET_K * 2,
            genesis_window: MAINNET_K * 2, // byronEraParams: 2k
        }
    }

    fn mainnet_shelley_params() -> EraParams {
        EraParams {
            epoch_size: MAINNET_SHELLEY_EPOCH_SIZE,
            slot_length_ms: MAINNET_SHELLEY_SLOT_MS,
            safe_zone: (3.0 * MAINNET_K as f64 / MAINNET_ACTIVE_SLOTS_COEFF).floor() as u64,
            genesis_window: 129_600, // shelleyEraParams: ceil(3k/f)
        }
    }

    // Preview testnet constants
    const PREVIEW_SHELLEY_EPOCH_SIZE: u64 = 86400;
    const PREVIEW_SHELLEY_SLOT_MS: u64 = 1000;
    const PREVIEW_K: u64 = 432;
    const PREVIEW_ACTIVE_SLOTS_COEFF: f64 = 0.05;

    fn preview_byron_params() -> EraParams {
        EraParams {
            epoch_size: 4320,
            slot_length_ms: 1000,
            safe_zone: PREVIEW_K * 2,
            genesis_window: PREVIEW_K * 2, // byronEraParams: 2k
        }
    }

    fn preview_shelley_params() -> EraParams {
        EraParams {
            epoch_size: PREVIEW_SHELLEY_EPOCH_SIZE,
            slot_length_ms: PREVIEW_SHELLEY_SLOT_MS,
            safe_zone: (3.0 * PREVIEW_K as f64 / PREVIEW_ACTIVE_SLOTS_COEFF).floor() as u64,
            genesis_window: 25_920, // shelleyEraParams: ceil(3*432/0.05)
        }
    }

    #[test]
    fn test_from_genesis_mainnet() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        assert_eq!(eh.len(), 2);
        assert_eq!(eh.current_era(), Era::Shelley);

        // Byron entry
        let byron = &eh.entries[0];
        assert_eq!(byron.era, Era::Byron);
        assert_eq!(byron.start, Bound::origin());
        let byron_end = byron.end.as_ref().unwrap();
        // 208 epochs * 21600 slots = 4,492,800 slots
        assert_eq!(byron_end.slot, 208 * 21600);
        assert_eq!(byron_end.epoch, 208);
        // Time: 4,492,800 slots * 20,000 ms/slot * 1e9 pico/ms
        let expected_time_pico = 4_492_800u128 * 20_000 * 1_000_000_000;
        assert_eq!(byron_end.time_pico, expected_time_pico);

        // Shelley entry: starts where Byron ended
        let shelley = &eh.entries[1];
        assert_eq!(shelley.era, Era::Shelley);
        assert_eq!(shelley.start, *byron_end);
        assert!(shelley.end.is_none()); // open
        assert_eq!(shelley.params.epoch_size, 432000);
        assert_eq!(shelley.params.slot_length_ms, 1000);
    }

    #[test]
    fn test_genesis_window_for_slot_per_era() {
        // GDD `slotToGenesisWindow` analogue: Byron slots → 2k, Shelley+ slots
        // → ceil(3k/f); past-horizon slots are an error (GDD must skip).
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );
        // Byron era slot
        assert_eq!(eh.genesis_window_for_slot(SlotNo(0)).unwrap(), 4320);
        assert_eq!(eh.genesis_window_for_slot(SlotNo(4_492_799)).unwrap(), 4320);
        // First Shelley slot and beyond (open era)
        assert_eq!(
            eh.genesis_window_for_slot(SlotNo(4_492_800)).unwrap(),
            129_600
        );
        assert_eq!(
            eh.genesis_window_for_slot(SlotNo(100_000_000)).unwrap(),
            129_600
        );
    }

    #[test]
    fn test_from_genesis_preview() {
        // Preview: shelley_transition_epoch = 0 (instant Byron→Shelley)
        let eh = EraHistory::from_genesis(preview_byron_params(), preview_shelley_params(), 0);

        assert_eq!(eh.len(), 2);
        assert_eq!(eh.current_era(), Era::Shelley);

        // Byron entry: zero-width (start == end == origin)
        let byron = &eh.entries[0];
        assert_eq!(byron.start, Bound::origin());
        assert_eq!(byron.end.as_ref().unwrap(), &Bound::origin());

        // Shelley entry: starts at origin
        let shelley = &eh.entries[1];
        assert_eq!(shelley.start, Bound::origin());
        assert!(shelley.end.is_none());
    }

    #[test]
    fn test_record_era_transitions() {
        // Start with preview-like history (instant Byron)
        let mut eh = EraHistory::from_genesis(preview_byron_params(), preview_shelley_params(), 0);

        // Record: Shelley→Allegra at epoch 0 (instant), Allegra→Mary at epoch 0,
        // Mary→Alonzo at epoch 0, Alonzo→Babbage at epoch 3, Babbage→Conway at epoch 646
        eh.record_era_transition(Era::Allegra, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Mary, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Alonzo, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Babbage, 3)
            .expect("valid transition");
        eh.record_era_transition(Era::Conway, 646)
            .expect("valid transition");

        assert_eq!(eh.len(), 7);
        assert_eq!(eh.current_era(), Era::Conway);

        // Verify continuity: each entry's start == previous entry's end
        for i in 1..eh.entries.len() {
            let prev_end = eh.entries[i - 1].end.as_ref().unwrap();
            assert_eq!(
                &eh.entries[i].start,
                prev_end,
                "entry {} start != entry {} end",
                i,
                i - 1
            );
        }

        // Verify Alonzo→Babbage boundary at epoch 3
        let alonzo = &eh.entries[4];
        assert_eq!(alonzo.era, Era::Alonzo);
        let alonzo_end = alonzo.end.as_ref().unwrap();
        assert_eq!(alonzo_end.epoch, 3);
        assert_eq!(alonzo_end.slot, 3 * PREVIEW_SHELLEY_EPOCH_SIZE);

        // Verify Babbage→Conway boundary at epoch 646
        let babbage = &eh.entries[5];
        assert_eq!(babbage.era, Era::Babbage);
        let babbage_end = babbage.end.as_ref().unwrap();
        assert_eq!(babbage_end.epoch, 646);
        assert_eq!(babbage_end.slot, 646 * PREVIEW_SHELLEY_EPOCH_SIZE);

        // Conway is open
        let conway = &eh.entries[6];
        assert_eq!(conway.era, Era::Conway);
        assert!(conway.end.is_none());
    }

    #[test]
    fn test_slot_to_wallclock_byron() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        let system_start = dugite_primitives::time::mainnet_system_start();

        // Slot 100 in Byron: 100 * 20s = 2000s from system start
        let time = eh.slot_to_wallclock(SlotNo(100), &system_start).unwrap();
        let expected = system_start.utc_time + chrono::Duration::seconds(2000);
        assert_eq!(time, expected);

        // Slot 0: exactly at system start
        let time = eh.slot_to_wallclock(SlotNo(0), &system_start).unwrap();
        assert_eq!(time, system_start.utc_time);
    }

    /// The last era has no end, so it holds slots whose time no clock can show. Such a
    /// slot is an error, not a panic and not a time before the start.
    #[test]
    fn a_slot_whose_time_is_out_of_range_has_none() {
        let params = |slot_length_ms| EraParams {
            epoch_size: 100,
            slot_length_ms,
            safe_zone: 40,
            genesis_window: 40,
        };
        let eh = EraHistory::from_genesis(params(20_000), params(1_000), 1);
        let start = SystemStart {
            utc_time: chrono::DateTime::from_timestamp(1_000_000, 0).unwrap(),
        };
        // From second 2000 on a slot lasts a second.
        let last = (chrono::DateTime::<chrono::Utc>::MAX_UTC - start.utc_time).num_seconds();
        let last = u64::try_from(last).unwrap() - 2_000 + 100;
        assert!(eh.slot_to_wallclock(SlotNo(last), &start).is_ok());
        for slot in [last + 1, 10_000_000_000_000, 1 << 63, u64::MAX] {
            assert!(
                eh.slot_to_wallclock(SlotNo(slot), &start).is_err(),
                "slot {slot}"
            );
        }
    }

    #[test]
    fn test_slot_to_wallclock_cross_era() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        let system_start = dugite_primitives::time::mainnet_system_start();

        // Byron end slot = 4,492,800. Shelley starts here.
        let byron_end_slot = 208 * 21600; // 4,492,800
        let byron_duration_secs = byron_end_slot as i64 * 20; // 89,856,000 seconds

        // Slot at Shelley start should equal Byron end time
        let time = eh
            .slot_to_wallclock(SlotNo(byron_end_slot), &system_start)
            .unwrap();
        let expected = system_start.utc_time + chrono::Duration::seconds(byron_duration_secs);
        assert_eq!(time, expected);

        // One Shelley slot later (1 second per slot)
        let time = eh
            .slot_to_wallclock(SlotNo(byron_end_slot + 1), &system_start)
            .unwrap();
        let expected = system_start.utc_time + chrono::Duration::seconds(byron_duration_secs + 1);
        assert_eq!(time, expected);

        // 100 Shelley slots later
        let time = eh
            .slot_to_wallclock(SlotNo(byron_end_slot + 100), &system_start)
            .unwrap();
        let expected = system_start.utc_time + chrono::Duration::seconds(byron_duration_secs + 100);
        assert_eq!(time, expected);
    }

    #[test]
    fn test_wallclock_to_slot_roundtrip() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );
        let system_start = dugite_primitives::time::mainnet_system_start();

        // Test roundtrip for various slots
        for slot in [
            0, 1, 100, 21599, 21600, 4_492_799, 4_492_800, 4_492_801, 5_000_000,
        ] {
            let time = eh.slot_to_wallclock(SlotNo(slot), &system_start).unwrap();
            let roundtrip = eh.wallclock_to_slot(time, &system_start).unwrap();
            assert_eq!(
                roundtrip,
                SlotNo(slot),
                "roundtrip failed for slot {}",
                slot
            );
        }
    }

    #[test]
    fn test_slot_to_epoch() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        // Slot 0 = epoch 0, offset 0 (Byron)
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(0)).unwrap();
        assert_eq!(epoch, EpochNo(0));
        assert_eq!(offset, 0);

        // Last slot of Byron epoch 0: slot 21599
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(21599)).unwrap();
        assert_eq!(epoch, EpochNo(0));
        assert_eq!(offset, 21599);

        // First slot of Byron epoch 1: slot 21600
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(21600)).unwrap();
        assert_eq!(epoch, EpochNo(1));
        assert_eq!(offset, 0);

        // First Shelley slot (slot 4,492,800 = epoch 208)
        let shelley_start = 208 * 21600;
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(shelley_start)).unwrap();
        assert_eq!(epoch, EpochNo(208));
        assert_eq!(offset, 0);

        // One Shelley slot in: slot 4,492,801 = epoch 208, offset 1
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(shelley_start + 1)).unwrap();
        assert_eq!(epoch, EpochNo(208));
        assert_eq!(offset, 1);

        // First slot of Shelley epoch 209: shelley_start + 432000
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(shelley_start + 432000)).unwrap();
        assert_eq!(epoch, EpochNo(209));
        assert_eq!(offset, 0);
    }

    #[test]
    fn test_epoch_first_slot() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        // Byron epoch 0 → slot 0
        assert_eq!(eh.epoch_first_slot(EpochNo(0)).unwrap(), SlotNo(0));

        // Byron epoch 1 → slot 21600
        assert_eq!(eh.epoch_first_slot(EpochNo(1)).unwrap(), SlotNo(21600));

        // Byron epoch 207 (last Byron epoch) → slot 207 * 21600
        assert_eq!(
            eh.epoch_first_slot(EpochNo(207)).unwrap(),
            SlotNo(207 * 21600)
        );

        // Shelley epoch 208 → slot 4,492,800 (= 208 * 21600)
        let shelley_start = 208 * 21600;
        assert_eq!(
            eh.epoch_first_slot(EpochNo(208)).unwrap(),
            SlotNo(shelley_start)
        );

        // Shelley epoch 209 → shelley_start + 432000
        assert_eq!(
            eh.epoch_first_slot(EpochNo(209)).unwrap(),
            SlotNo(shelley_start + 432000)
        );
    }

    #[test]
    fn test_past_horizon_error() {
        // Create a history with only Byron (closed at epoch 10) and Shelley (closed at epoch 20)
        let byron_params = EraParams {
            epoch_size: 100,
            slot_length_ms: 1000,
            safe_zone: 200,
            genesis_window: 100,
        };
        let shelley_params = EraParams {
            epoch_size: 100,
            slot_length_ms: 1000,
            safe_zone: 200,
            genesis_window: 100,
        };
        let mut eh = EraHistory::from_genesis(byron_params, shelley_params, 10);
        // Close Shelley at epoch 20 and open Allegra
        eh.record_era_transition(Era::Allegra, 20)
            .expect("valid transition");

        // Allegra is the open era (epoch 20+), so slots in Allegra should work
        let (epoch, _) = eh.slot_to_epoch(SlotNo(2500)).unwrap();
        assert_eq!(epoch, EpochNo(25)); // slot 2500 in era starting at epoch 20, slot 2000: (2500-2000)/100 + 20 = 25

        // But if we remove the open era by closing it too...
        // Actually, with the current API we always have one open era, so PastHorizon
        // would only trigger for slots before slot 0 (impossible with u64).
        // The error is mainly a safety valve; let's just verify the error type exists.
        let system_start = dugite_primitives::time::mainnet_system_start();
        let before_start = system_start.utc_time - chrono::Duration::seconds(100);
        let result = eh.wallclock_to_slot(before_start, &system_start);
        assert!(result.is_err());
        assert!(result.unwrap_err().msg.contains("before system start"));
    }

    #[test]
    fn test_mainnet_era_summaries() {
        // Build full mainnet history with all era transitions
        let mut eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        // Mainnet era transitions (from build_era_summaries hardcoded values):
        // Shelley→Allegra: not explicitly tracked in current code (Shelley covers 208..365)
        // but in Haskell, each era has its own entry. For simplicity, the current
        // build_era_summaries groups Shelley/Allegra/Mary/Alonzo as one "Shelley" era.
        //
        // For this test, we verify the Byron entry matches the hardcoded values.
        let exports = eh.to_era_summary_exports();
        assert_eq!(exports.len(), 2); // Byron + Shelley (open)

        let byron = &exports[0];
        assert_eq!(byron.start_slot, 0);
        assert_eq!(byron.start_epoch, 0);
        assert_eq!(byron.start_time_pico, 0);
        assert_eq!(byron.epoch_size, 21600);
        assert_eq!(byron.slot_length_ms, 20000);
        assert_eq!(byron.safe_zone, 4320); // 2 * 2160
        assert_eq!(byron.genesis_window, 4320);

        // Per-era genesis window (Haskell eraGenesisWin): Byron = 2k, Shelley+
        // = ceil(3k/f) — the N2C era-summaries export must carry the per-era
        // value, NOT a uniform 2k.
        let shelley_export = &exports[1];
        assert_eq!(shelley_export.genesis_window, 129_600);

        let byron_end = byron.end.as_ref().unwrap();
        assert_eq!(byron_end.slot, 4_492_800);
        assert_eq!(byron_end.epoch, 208);

        // Now add Babbage and Conway transitions (matching current hardcoded values)
        // In current code: Shelley covers 208..365, Babbage 365..507, Conway 507+
        eh.record_era_transition(Era::Babbage, 365)
            .expect("valid transition");
        eh.record_era_transition(Era::Conway, 507)
            .expect("valid transition");

        let exports = eh.to_era_summary_exports();
        assert_eq!(exports.len(), 4); // Byron, Shelley, Babbage, Conway

        // Shelley end = Babbage start
        let shelley = &exports[1];
        let shelley_end = shelley.end.as_ref().unwrap();
        assert_eq!(shelley_end.epoch, 365);
        // Shelley slot = 4,492,800 + (365 - 208) * 432,000 = 4,492,800 + 67,824,000 = 72,316,800
        assert_eq!(shelley_end.slot, 4_492_800 + (365 - 208) * 432_000);

        let babbage = &exports[2];
        assert_eq!(babbage.start_slot, shelley_end.slot);
        assert_eq!(babbage.start_epoch, 365);
        let babbage_end = babbage.end.as_ref().unwrap();
        assert_eq!(babbage_end.epoch, 507);

        let conway = &exports[3];
        assert_eq!(conway.start_slot, babbage_end.slot);
        assert_eq!(conway.start_epoch, 507);
        assert!(conway.end.is_none());
    }

    /// An era cannot end before it starts: a hard error in every build profile,
    /// with the history left untouched (a release build used to wrap).
    #[test]
    fn recording_a_transition_before_the_era_start_is_an_error() {
        let mut eh =
            EraHistory::from_genesis(mainnet_byron_params(), mainnet_shelley_params(), 208);
        let before = eh.clone();
        let err = eh
            .record_era_transition(Era::Allegra, 0)
            .expect_err("epoch 0 precedes the Shelley start at 208");
        assert_eq!(err.start_epoch, 208);
        assert_eq!(err.transition_epoch, 0);
        assert_eq!(eh.len(), before.len());
        assert_eq!(eh.current_era(), Era::Shelley);
        assert_eq!(eh.entries(), before.entries(), "nothing was mutated");
        eh.record_era_transition(Era::Allegra, 208)
            .expect("a zero-width Shelley is fine");
    }

    #[test]
    fn test_zero_width_eras() {
        // Preview testnet pattern: Byron/Shelley/Allegra/Mary all at epoch 0
        let mut eh = EraHistory::from_genesis(
            preview_byron_params(),
            preview_shelley_params(),
            0, // instant Byron
        );

        eh.record_era_transition(Era::Allegra, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Mary, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Alonzo, 0)
            .expect("valid transition");

        // All zero-width eras start and end at origin
        for i in 0..4 {
            let entry = &eh.entries[i];
            assert_eq!(entry.start, Bound::origin());
            assert_eq!(entry.end.as_ref().unwrap(), &Bound::origin());
        }

        // Alonzo starts at origin and is open
        assert_eq!(eh.entries[4].era, Era::Alonzo);
        assert_eq!(eh.entries[4].start, Bound::origin());
        assert!(eh.entries[4].end.is_none());

        // Slot 0 should resolve to Alonzo (the last era containing slot 0)
        // — actually slot 0 is contained by all zero-width eras AND Alonzo.
        // Our find_era_for_slot checks the last (open) era first, so it returns Alonzo.
        let (epoch, offset) = eh.slot_to_epoch(SlotNo(0)).unwrap();
        assert_eq!(epoch, EpochNo(0));
        assert_eq!(offset, 0);

        // Close Alonzo at epoch 3, open Babbage
        eh.record_era_transition(Era::Babbage, 3)
            .expect("valid transition");

        // Slot at epoch 3 start = 3 * 86400 = 259200
        let (epoch, _) = eh.slot_to_epoch(SlotNo(259200)).unwrap();
        assert_eq!(epoch, EpochNo(3));
    }

    #[test]
    fn test_preview_era_summaries() {
        // Build full preview history matching current hardcoded values
        let mut eh = EraHistory::from_genesis(preview_byron_params(), preview_shelley_params(), 0);

        // Preview: Byron/Shelley/Allegra/Mary at epoch 0 (instant)
        // Alonzo 0→3, Babbage 3→646, Conway 646+
        eh.record_era_transition(Era::Allegra, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Mary, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Alonzo, 0)
            .expect("valid transition");
        eh.record_era_transition(Era::Babbage, 3)
            .expect("valid transition");
        eh.record_era_transition(Era::Conway, 646)
            .expect("valid transition");

        let exports = eh.to_era_summary_exports();
        assert_eq!(exports.len(), 7);

        // Byron through Mary: zero-width at origin
        for e in exports.iter().take(4) {
            assert_eq!(e.start_slot, 0);
            assert_eq!(e.start_epoch, 0);
            assert_eq!(e.start_time_pico, 0);
            let end = e.end.as_ref().unwrap();
            assert_eq!(end.slot, 0);
            assert_eq!(end.epoch, 0);
        }

        // Alonzo: 0→3
        let alonzo = &exports[4];
        assert_eq!(alonzo.start_epoch, 0);
        let alonzo_end = alonzo.end.as_ref().unwrap();
        assert_eq!(alonzo_end.epoch, 3);
        assert_eq!(alonzo_end.slot, 3 * PREVIEW_SHELLEY_EPOCH_SIZE);

        // Babbage: 3→646
        let babbage = &exports[5];
        assert_eq!(babbage.start_epoch, 3);
        let babbage_end = babbage.end.as_ref().unwrap();
        assert_eq!(babbage_end.epoch, 646);

        // Conway: 646→open
        let conway = &exports[6];
        assert_eq!(conway.start_epoch, 646);
        assert!(conway.end.is_none());
    }

    #[test]
    fn test_serde_roundtrip() {
        let eh = EraHistory::from_genesis(
            mainnet_byron_params(),
            mainnet_shelley_params(),
            MAINNET_SHELLEY_TRANSITION_EPOCH,
        );

        let json = serde_json::to_string(&eh).unwrap();
        let deserialized: EraHistory = serde_json::from_str(&json).unwrap();

        assert_eq!(eh.entries.len(), deserialized.entries.len());
        for (a, b) in eh.entries.iter().zip(deserialized.entries.iter()) {
            assert_eq!(a.era, b.era);
            assert_eq!(a.start, b.start);
            assert_eq!(a.end, b.end);
            assert_eq!(a.params, b.params);
        }
    }

    #[test]
    fn test_custom_network() {
        // Custom network with non-standard epoch length and slot duration
        let byron_params = EraParams {
            epoch_size: 500,
            slot_length_ms: 2000, // 2s slots
            safe_zone: 100,
            genesis_window: 100,
        };
        let shelley_params = EraParams {
            epoch_size: 1000,
            slot_length_ms: 500, // 0.5s slots
            safe_zone: 200,
            genesis_window: 100,
        };

        let eh = EraHistory::from_genesis(byron_params, shelley_params, 5);
        let system_start = dugite_primitives::time::mainnet_system_start();

        // Byron: 5 epochs * 500 slots = 2500 slots at 2s each = 5000s
        let byron_end_slot = 5 * 500;
        assert_eq!(byron_end_slot, 2500);

        let time = eh.slot_to_wallclock(SlotNo(2500), &system_start).unwrap();
        let expected = system_start.utc_time + chrono::Duration::seconds(5000);
        assert_eq!(time, expected);

        // Shelley slot 2501 = Byron duration + 1 * 0.5s = 5000.5s
        let time = eh.slot_to_wallclock(SlotNo(2501), &system_start).unwrap();
        let expected = system_start.utc_time + chrono::Duration::milliseconds(5_000_500);
        assert_eq!(time, expected);

        // Roundtrip
        let slot = eh.wallclock_to_slot(time, &system_start).unwrap();
        assert_eq!(slot, SlotNo(2501));
    }

    // -----------------------------------------------------------------------
    // safe_zone_horizon_slot — mirrors Haskell `HardFork.History.Summary`
    // -----------------------------------------------------------------------

    /// Devnet-shaped EraHistory: instant Byron→Shelley at epoch 0, single open
    /// Shelley-flavoured era with `epoch_size=400, slot_length=1s,
    /// safe_zone=360` — identical to `config/spec/shelley-spec.json` for
    /// the local devnet.
    fn devnet_400_safe360() -> EraHistory {
        let p = EraParams {
            epoch_size: 400,
            slot_length_ms: 1000,
            safe_zone: 360,
            genesis_window: 120,
        };
        EraHistory::from_genesis(p.clone(), p, 0)
    }

    #[test]
    fn test_safe_zone_horizon_matches_haskell_dump_at_tip_267() {
        // Captured verbatim from cardano-node 11.0.1 PastHorizon error
        // in evidence/round1-attempt1:
        //   block 046d35638b... at slot=267, requested SlotNo 865,
        //   eraEnd boundSlot = 800.
        // dugite must compute horizon=800 for the same inputs.
        let eh = devnet_400_safe360();
        // The block was *forged* at slot 267, so the tip at validation time
        // is the block's predecessor: slot 265. The Haskell `anchor` is
        // `next ledgerTip = 265 + 1 = 266`. 266 + 360 = 626. Round up to
        // next epoch boundary in an epoch_size=400 era: epoch 1 starts at
        // slot 400, epoch 2 at slot 800. 626 is in epoch 1, so the
        // horizon is the *next* boundary: slot 800.
        let horizon = eh.safe_zone_horizon_slot(SlotNo(265)).unwrap();
        assert_eq!(horizon, 800, "horizon must match the Haskell EraEnd");
        // And the requested SlotNo 865 from the rejection MUST be past
        // the horizon (>= 800).
        assert!(865 >= horizon);
    }

    #[test]
    fn test_safe_zone_horizon_at_origin() {
        // Anchor = max(0+1, 0) = 1. 1 + 360 = 361. Round up: 361 is in
        // epoch 0 (slots 0..399), so the next-boundary horizon is 400.
        let eh = devnet_400_safe360();
        assert_eq!(eh.safe_zone_horizon_slot(SlotNo(0)), Some(400));
    }

    #[test]
    fn test_safe_zone_horizon_exact_epoch_boundary_input() {
        // ledger_tip = 39: anchor = 40, 40 + 360 = 400. r == 0 → q = 1.
        // hi_epoch_offset = 1 → horizon = 400. The Haskell formula gives
        // the same: `divMod 400 400 = (1, 0)`, take `q` (not q+1).
        let eh = devnet_400_safe360();
        assert_eq!(eh.safe_zone_horizon_slot(SlotNo(39)), Some(400));
    }

    #[test]
    fn test_safe_zone_horizon_slides_with_tip() {
        // As the chain advances, the horizon slides forward but always
        // rounds up to an epoch boundary. ledger_tip = 740 (deep in
        // epoch 1): anchor = 741, +360 = 1101. Round to next boundary in
        // epoch_size=400: 1200 (epoch 3 start).
        let eh = devnet_400_safe360();
        assert_eq!(eh.safe_zone_horizon_slot(SlotNo(740)), Some(1200));
    }

    #[test]
    fn test_phase2_apply_horizon_is_start_of_tip_epoch_plus_two() {
        // #733 correction 1: the conservative apply horizon must cover the
        // TransitionKnown case (HF enacted at E = tipEpoch+1 → next era's
        // safe zone from its start → horizon = start of E+1). For all
        // Shelley-shaped eras (safe_zone < epoch_size) that is the start of
        // tipEpoch + 2.
        let eh = devnet_400_safe360();
        // tip 265 in epoch 0: unknown-case = 800 (epoch 2 start);
        // known-case = start of epoch 2 = 800. max = 800.
        assert_eq!(eh.phase2_apply_horizon_slot(SlotNo(265)), Some(800));
        // tip 39 in epoch 0: unknown-case = 400; known-case = 800. max=800
        // — one full epoch beyond the unknown bound (the gap the issue
        // documents).
        assert_eq!(eh.phase2_apply_horizon_slot(SlotNo(39)), Some(800));
        // tip 740 in epoch 1: unknown-case = 1200; known = start of epoch 3
        // = 1200. max = 1200.
        assert_eq!(eh.phase2_apply_horizon_slot(SlotNo(740)), Some(1200));
        // Apply horizon is always >= the admission (unknown-case) horizon.
        for tip in [0u64, 39, 265, 399, 400, 740, 1199] {
            assert!(
                eh.phase2_apply_horizon_slot(SlotNo(tip)).unwrap()
                    >= eh.safe_zone_horizon_slot(SlotNo(tip)).unwrap(),
                "apply horizon must dominate the admission horizon (tip={tip})"
            );
        }
    }

    #[test]
    fn test_phase2_apply_horizon_zero_safe_zone_unbounded() {
        let p = EraParams {
            epoch_size: 400,
            slot_length_ms: 1000,
            safe_zone: 0,
            genesis_window: 120,
        };
        let eh = EraHistory::from_genesis(p.clone(), p, 0);
        assert_eq!(eh.phase2_apply_horizon_slot(SlotNo(100)), None);
    }

    #[test]
    fn test_safe_zone_horizon_zero_safe_zone_returns_none() {
        // safe_zone=0 → unbounded — no horizon enforcement.
        let p = EraParams {
            epoch_size: 400,
            slot_length_ms: 1000,
            safe_zone: 0,
            genesis_window: 120,
        };
        let eh = EraHistory::from_genesis(p.clone(), p, 0);
        assert_eq!(eh.safe_zone_horizon_slot(SlotNo(100)), None);
    }

    #[test]
    fn test_safe_zone_horizon_mainnet_proportions() {
        // Mainnet Conway-shaped: epoch=432000, safe_zone = 3k/f = 3*2160/0.05
        // = 129600. ledger_tip = 100_000_000 (deep into the chain). anchor =
        // 100_000_001. +129600 = 100_129_601. Round up to next 432000-slot
        // epoch boundary: (100_129_601 - shelley_start) / 432000.
        // We use a simple custom EraHistory anchored at slot 0 to avoid
        // hard-coding Byron — same arithmetic, smaller numbers.
        let p = EraParams {
            epoch_size: 432000,
            slot_length_ms: 1000,
            safe_zone: 129600,
            genesis_window: 129600,
        };
        let eh = EraHistory::from_genesis(p.clone(), p, 0);
        // anchor=1, +129600 = 129601. r=129601, q=0, q+1=1. horizon = 432000.
        assert_eq!(eh.safe_zone_horizon_slot(SlotNo(0)), Some(432000));
    }
}

/// The era summary a ledger tip gives (`EraHistory::summary_at_tip`): the open era
/// ends at the safe-zone horizon, and a time at or past it has no slot.
///
/// Haskell: `reconstructSummary` / `applySafeZone` (`HardFork/Combinator/State/
/// Infra.hs` L194-304), `slotToEpochBound` (`History/Summary.hs` L164-171), and the
/// query's exclusive era end (`History/Qry.hs` L330-336, L425-429, L606-617).
#[cfg(test)]
mod horizon_tests {
    use super::*;
    use chrono::{DateTime, Utc};

    /// k = 40, f = 1/2: the safe zone is `ceil(3k/f)` = 240 slots; epochs of 100
    /// one-second slots; Shelley from the system start.
    fn params() -> EraParams {
        EraParams {
            epoch_size: 100,
            slot_length_ms: 1000,
            safe_zone: 240,
            genesis_window: 240,
        }
    }

    fn start() -> SystemStart {
        SystemStart {
            utc_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00.348Z")
                .unwrap()
                .with_timezone(&Utc),
        }
    }

    fn at_ms(ms: i64) -> DateTime<Utc> {
        start().utc_time + chrono::Duration::milliseconds(ms)
    }

    fn eh() -> EraHistory {
        EraHistory::from_genesis(params(), params(), 0)
    }

    /// The horizon, in slots, of the summary a ledger at `tip` gives.
    fn horizon(eh: &EraHistory, tip: Option<u64>) -> u64 {
        eh.summary_at_tip(tip.map(SlotNo))
            .horizon()
            .expect("the open era is bounded")
            .slot
    }

    /// The tip is 1000: the safe zone counts from `next tip` = 1001, so the end
    /// is the first epoch boundary at or after 1241, which is slot 1300.
    #[test]
    fn the_open_era_ends_at_the_epoch_rounded_safe_zone_from_the_tip() {
        assert_eq!(horizon(&eh(), Some(1000)), 1300);
    }

    /// 1001 + 240 = 1241 is not a boundary and rounds up; a tip whose
    /// `next tip + safe zone` IS a boundary does not round further.
    /// Tip 959: 960 + 240 = 1200 -> 1200. Tip 960: 961 + 240 = 1201 -> 1300.
    #[test]
    fn the_horizon_is_off_by_one_exact_at_an_epoch_boundary() {
        assert_eq!(horizon(&eh(), Some(959)), 1200);
        assert_eq!(horizon(&eh(), Some(960)), 1300);
    }

    /// `next Origin = 0`: from Origin the safe zone counts from slot 0 (the era
    /// start), 240 slots, rounded up to 300.
    #[test]
    fn from_origin_the_safe_zone_counts_from_the_era_start() {
        assert_eq!(horizon(&eh(), None), 300);
    }

    /// The end is EXCLUSIVE: the last known slot is `horizon - 1`, and at the
    /// horizon itself (and after) there is no slot.
    #[test]
    fn the_last_known_instant_is_just_before_the_horizon() {
        let eh = eh();
        let summary = eh.summary_at_tip(Some(SlotNo(1000)));
        let last = summary
            .wallclock_to_slot(at_ms(1_299_999), &start())
            .unwrap();
        assert_eq!(last.slot, SlotNo(1299));
        let at_end = summary.wallclock_to_slot(at_ms(1_300_000), &start());
        assert!(at_end.is_err(), "the horizon itself is past it: {at_end:?}");
        assert!(summary
            .wallclock_to_slot(at_ms(9_999_000), &start())
            .is_err());
    }

    /// `slotToWallclock` has the same exclusive end: slot 1299 is the last with a
    /// time, and it is where `wallclock_to_slot` puts that time.
    #[test]
    fn a_slot_has_a_time_up_to_the_horizon() {
        let summary = eh().summary_at_tip(Some(SlotNo(1000)));
        let last = summary.slot_to_wallclock(SlotNo(1299), &start()).unwrap();
        assert_eq!(last, at_ms(1_299_000));
        assert_eq!(
            summary.wallclock_to_slot(last, &start()).unwrap().slot,
            SlotNo(1299)
        );
        for slot in [1300, u64::MAX] {
            let time = summary.slot_to_wallclock(SlotNo(slot), &start());
            assert!(time.is_err(), "slot {slot}: {time:?}");
        }
    }

    /// Within the safe zone the slot is computed, with the time spent in it and
    /// the time left in it (the third `wallclockToSlot` component), the latter
    /// from the slot length and NOT from the next slot's start, which does not
    /// exist for the last slot before the horizon.
    #[test]
    fn within_the_safe_zone_the_slot_and_the_time_left_are_computed() {
        let summary = eh().summary_at_tip(Some(SlotNo(1000)));
        let a = summary
            .wallclock_to_slot(at_ms(1_250_250), &start())
            .unwrap();
        assert_eq!(a.slot, SlotNo(1250));
        assert_eq!(a.time_in_slot_pico, 250 * 1_000_000_000);
        assert_eq!(a.time_left_pico, 750 * 1_000_000_000);
        let last = summary
            .wallclock_to_slot(at_ms(1_299_500), &start())
            .unwrap();
        assert_eq!(last.slot, SlotNo(1299));
        assert_eq!(last.time_left_pico, 500 * 1_000_000_000);
    }

    /// A time before the system start has no slot.
    #[test]
    fn a_time_before_the_system_start_has_no_slot() {
        let summary = eh().summary_at_tip(Some(SlotNo(10)));
        assert!(summary.wallclock_to_slot(at_ms(-1), &start()).is_err());
    }

    /// The horizon follows the tip: a later tip moves it later.
    #[test]
    fn the_horizon_follows_the_ledger_tip() {
        let eh = eh();
        assert!(horizon(&eh, Some(2000)) > horizon(&eh, Some(1000)));
        let s = eh.summary_at_tip(Some(SlotNo(2000)));
        assert!(s.wallclock_to_slot(at_ms(1_300_000), &start()).is_ok());
    }

    /// An era with no safe zone (`safe_zone == 0`) stays unbounded.
    #[test]
    fn a_zero_safe_zone_is_unbounded() {
        let p = EraParams {
            safe_zone: 0,
            ..params()
        };
        let eh = EraHistory::from_genesis(p.clone(), p, 0);
        let s = eh.summary_at_tip(Some(SlotNo(1000)));
        assert!(s.horizon().is_none());
        assert!(s.wallclock_to_slot(at_ms(99_999_000), &start()).is_ok());
    }

    /// A tip in an earlier era whose successor the history holds: the tip's era
    /// keeps its end, the successor is bounded from ITS OWN start, and nothing
    /// after the successor is in the summary (`TransitionKnown`,
    /// `State/Infra.hs` L211-235).
    #[test]
    fn a_known_transition_bounds_the_next_era_from_its_own_start() {
        let mut eh = eh();
        eh.record_era_transition(Era::Alonzo, 10).unwrap(); // slot 1000
        eh.record_era_transition(Era::Babbage, 20).unwrap(); // slot 2000
        let s = eh.summary_at_tip(Some(SlotNo(500)));
        assert_eq!(
            s.entries().len(),
            3,
            "Byron, Shelley, and the successor of Shelley only"
        );
        // Alonzo: start 1000, + 240 = 1240 -> 1300 (counts from ITS start, not the tip).
        assert_eq!(s.horizon().unwrap().slot, 1300);
        assert!(s.wallclock_to_slot(at_ms(1_299_000), &start()).is_ok());
        assert!(s.wallclock_to_slot(at_ms(1_300_000), &start()).is_err());
    }
}
