//! The mempool's capacity and each transaction's charge against it, in Haskell's units.
//!
//! cardano-node (ouroboros-consensus release-5.4.0.1) bounds its mempool by a multi-dimensional
//! `TxMeasure`, not by a transaction count:
//!
//! - `Mempool/Capacity.hs` L64-90 `computeMempoolCapacity`: with no override the capacity is
//!   `stimes 2` of one unit, the ledger's `blockCapacityTxMeasure` plus what a Leios endorser
//!   block may hold (`mempoolEbReservation`: zero in every era up to Conway, and in Dijkstra
//!   while no quorum can vote; the ledger's `endorser_block_capacity_at`). An override of `x` bytes is
//!   reinterpreted as the least number of units, at least 1, whose byte size is no less than
//!   `x` (`(x + oneUnitBytes - 1) div oneUnitBytes`, at `Word32`; `x div oneUnitBytes` when the
//!   addition overflows), and EVERY dimension is that many units.
//! - `Shelley/Ledger/Mempool.hs` L200-205: `fixedBlockBodyOverhead = 1024`,
//!   `perTxOverhead = 4`; L414-424 `txsMaxBytes = maxBlockBodySize - fixedBlockBodyOverhead`;
//!   L426-436 `txInBlockSize`: a tx of `sizeTxF` bytes over `ppMaxTxSizeL` is refused with
//!   `MaxTxSizeUTxO`, otherwise it measures `txsz + perTxOverhead` bytes.
//! - L622-633 `blockCapacityAlonzoMeasure` adds `ppMaxBlockExUnitsL`; L635-656
//!   `txMeasureAlonzo`: a tx whose summed redeemer `ExUnits` exceed `ppMaxTxExUnitsL`
//!   (pointwise) is refused with `ExUnitsTooBigUTxO`, otherwise it measures those `ExUnits`.
//! - L739-753 `blockCapacityConwayMeasure` adds `ppMaxRefScriptSizePerBlockG` (Conway: the
//!   constant `1024 * 1024`, cardano-ledger 95b369053f `Conway/PParams.hs` L983); L755-778
//!   `txMeasureRefScripts`: `txNonDistinctRefScriptsSize` over the mempool's ledger state,
//!   refused with `ConwayTxRefScriptsSizeTooBig` over `ppMaxRefScriptSizePerTxG` (`200 * 1024`,
//!   L982).
//! - L546-589 (Shelley, Allegra, Mary): bytes only (`TrivialTxMeasurePhase2`); L712-728
//!   (Alonzo) and L869-885 (Babbage): bytes and `ExUnits`; L887-903 (Conway): bytes, `ExUnits`
//!   and reference-script bytes. A dimension an era does not have is unbounded here.
//! - cardano-node 11.2.3 applies no override unless the configuration sets
//!   `MempoolCapacityBytesOverride` (`Cardano/Node/Configuration/POM.hs` L787
//!   `pncMaybeMempoolCapacityOverride = mempty`; ouroboros-consensus-diffusion `Node.hs` L976
//!   `mempoolCapacityOverride = NoMempoolCapacityBytesOverride`).

use dugite_ledger::utxo::UtxoLookup;
use dugite_ledger::validation::{
    max_ref_script_size_per_block, max_ref_script_size_per_tx, ValidationError,
};
use dugite_primitives::era::Era;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::Transaction;
use tracing::debug;

/// `fixedBlockBodyOverhead` (`Shelley/Ledger/Mempool.hs` L200-201).
pub const FIXED_BLOCK_BODY_OVERHEAD: u64 = 1024;
/// `perTxOverhead` (`Shelley/Ledger/Mempool.hs` L204-205).
pub const PER_TX_OVERHEAD: u64 = 4;

/// One point of Haskell's `TxMeasure`: what a transaction costs, or what the mempool holds.
///
/// `bytes` includes the per-transaction overhead of 4. A dimension the era does not measure is
/// `0` in a transaction's measure and `u64::MAX` in a capacity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxMeasure {
    pub bytes: u64,
    pub ex_mem: u64,
    pub ex_steps: u64,
    pub ref_scripts_bytes: u64,
}

impl TxMeasure {
    /// `Measure.plus`, saturating.
    pub fn plus(self, other: TxMeasure) -> TxMeasure {
        TxMeasure {
            bytes: self.bytes.saturating_add(other.bytes),
            ex_mem: self.ex_mem.saturating_add(other.ex_mem),
            ex_steps: self.ex_steps.saturating_add(other.ex_steps),
            ref_scripts_bytes: self
                .ref_scripts_bytes
                .saturating_add(other.ref_scripts_bytes),
        }
    }

    /// `Measure.<=`: every dimension is no greater.
    pub fn fits_within(&self, capacity: &TxMeasure) -> bool {
        self.bytes <= capacity.bytes
            && self.ex_mem <= capacity.ex_mem
            && self.ex_steps <= capacity.ex_steps
            && self.ref_scripts_bytes <= capacity.ref_scripts_bytes
    }

    fn times(self, n: u64) -> TxMeasure {
        TxMeasure {
            bytes: self.bytes.saturating_mul(n),
            ex_mem: self.ex_mem.saturating_mul(n),
            ex_steps: self.ex_steps.saturating_mul(n),
            ref_scripts_bytes: self.ref_scripts_bytes.saturating_mul(n),
        }
    }
}

/// What a Leios endorser block may hold, or holds (`DijkstraEbMeasure`, ouroboros-consensus 12.0.1
/// `Shelley/Ledger/Mempool.hs` L867-889).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EndorserBlockMeasure {
    /// Of the transactions that it names.
    pub transactions: TxMeasure,
    /// The bytes that name them, without what is around them.
    pub references: u64,
}

/// The most bytes around the references of an endorser block (`maxFramingSize`, `Leios/Types.hs`).
const ENDORSER_BLOCK_FRAMING: u64 = 5;

impl EndorserBlockMeasure {
    /// The capacity where `maxEndorserBlockReferencesSize` is `max_references_size`
    /// (`leiosEndorserBlockCapacity`, `referencesCapacity`).
    pub fn capacity(transactions: TxMeasure, max_references_size: u64) -> Self {
        Self {
            transactions,
            references: max_references_size.saturating_sub(ENDORSER_BLOCK_FRAMING),
        }
    }

    /// What a transaction with this measure takes of it (`txEbMeasureDijkstra`). The length that
    /// its reference is charged for is the one in the measure, 4 bytes more than the one it names.
    pub fn of(tx: TxMeasure) -> Self {
        let length = match tx.bytes {
            0..=23 => 1,
            24..=0xff => 2,
            0x100..=0xffff => 3,
            0x1_0000..=0xffff_ffff => 5,
            _ => 9,
        };
        Self {
            transactions: tx,
            references: 34 + length,
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            transactions: self.transactions.plus(other.transactions),
            references: self.references.saturating_add(other.references),
        }
    }

    fn fits_within(&self, capacity: &Self) -> bool {
        self.transactions.fits_within(&capacity.transactions)
            && self.references <= capacity.references
    }
}

/// The transactions that the forger takes: those of the block, and those after them that go into
/// the endorser block that it announces, each as the forger wants it there.
#[derive(Debug)]
pub struct Chosen<E> {
    pub block: Vec<Transaction>,
    pub endorser_block: Vec<E>,
}

impl<E> Default for Chosen<E> {
    fn default() -> Self {
        Self {
            block: Vec::new(),
            endorser_block: Vec::new(),
        }
    }
}

/// Fills a block and then an endorser block, as `snapshotPartitionWithInitialPayload` cuts the
/// mempool (ouroboros-consensus 12.0.1 `Mempool/Impl/Common.hs`): the first transaction that does
/// not fit the block is the first of the endorser block, whatever comes after it, and the first
/// one that does not fit there is the last one looked at.
pub(crate) struct Filling<E> {
    block: TxMeasure,
    endorser_block: Option<EndorserBlockMeasure>,
    in_block: TxMeasure,
    in_endorser_block: EndorserBlockMeasure,
    block_is_full: bool,
    pub(crate) chosen: Chosen<E>,
}

impl<E> Filling<E> {
    pub(crate) fn new(block: TxMeasure, endorser_block: Option<EndorserBlockMeasure>) -> Self {
        Self {
            block,
            endorser_block,
            in_block: TxMeasure::default(),
            in_endorser_block: EndorserBlockMeasure::default(),
            block_is_full: false,
            chosen: Chosen::default(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.chosen.block.len() + self.chosen.endorser_block.len()
    }

    /// `false` if it fits neither.
    pub(crate) fn take(
        &mut self,
        tx: &Transaction,
        measure: TxMeasure,
        endorse: impl FnOnce(&Transaction) -> E,
    ) -> bool {
        if !self.block_is_full {
            let with = self.in_block.plus(measure);
            if with.fits_within(&self.block) {
                self.in_block = with;
                self.chosen.block.push(tx.clone());
                return true;
            }
            debug!(
                target: "forge",
                tx = %tx.hash,
                ?measure,
                used = ?self.in_block,
                max = ?self.block,
                "TraceForgeBlockFull: a limit of the block is reached",
            );
            self.block_is_full = true;
        }
        let Some(capacity) = &self.endorser_block else {
            return false;
        };
        let with = self
            .in_endorser_block
            .plus(EndorserBlockMeasure::of(measure));
        if !with.fits_within(capacity) {
            debug!(
                target: "forge",
                tx = %tx.hash,
                ?measure,
                used = ?self.in_endorser_block,
                max = ?capacity,
                "A limit of the endorser block is reached",
            );
            return false;
        }
        self.in_endorser_block = with;
        self.chosen.endorser_block.push(endorse(tx));
        true
    }
}

/// `blockCapacityTxMeasure` for a ledger in `era` with protocol parameters `pp`.
///
/// `maxBlockBodySize - 1024` is a `Word32` subtraction in Haskell, which assumes the body size
/// is the larger; dugite saturates at 0. Dijkstra is measured as Conway (its reference-script
/// limits read from the protocol parameters).
pub fn block_capacity(pp: &ProtocolParameters, era: Era) -> TxMeasure {
    let unbounded_ex = era < Era::Alonzo;
    TxMeasure {
        bytes: pp
            .max_block_body_size
            .saturating_sub(FIXED_BLOCK_BODY_OVERHEAD),
        ex_mem: if unbounded_ex {
            u64::MAX
        } else {
            pp.max_block_ex_units.mem
        },
        ex_steps: if unbounded_ex {
            u64::MAX
        } else {
            pp.max_block_ex_units.steps
        },
        ref_scripts_bytes: max_ref_scripts_per_block(pp, era).unwrap_or(u64::MAX),
    }
}

/// `computeMempoolCapacity`: `unit_count` units of `unit`, the [`block_capacity`] plus that of an
/// endorser block, where `unit_count` is 2
/// with no override and, with an override of `override_bytes`, the least number of units (at
/// least 1) holding that many bytes.
pub fn compute_mempool_capacity(unit: TxMeasure, override_bytes: Option<u32>) -> TxMeasure {
    let unit_count = match override_bytes {
        None => 2,
        Some(x) => {
            // `ByteSize32 oneUnitBytes`: a `Word32`. A zero-byte unit would be a division by
            // zero in Haskell; it is counted as one byte here.
            let one = u32::try_from(unit.bytes).unwrap_or(u32::MAX).max(1);
            let units = match x.checked_add(one) {
                None => x / one,
                Some(_) => x.div_ceil(one),
            };
            u64::from(units.max(1))
        }
    };
    unit.times(unit_count)
}

/// The ledger's per-block reference-script limit, for the eras that measure reference scripts.
fn max_ref_scripts_per_block(pp: &ProtocolParameters, era: Era) -> Option<u64> {
    (era >= Era::Conway).then(|| max_ref_script_size_per_block(pp))
}

/// The ledger's per-transaction limit, for the same eras.
fn max_ref_scripts_per_tx(pp: &ProtocolParameters, era: Era) -> Option<u64> {
    (era >= Era::Conway).then(|| max_ref_script_size_per_tx(pp))
}

/// The summed `ExUnits` the transaction's redeemers declare (`getTotalExUnits`), as memory and
/// steps.
pub fn tx_total_ex_units(tx: &Transaction) -> (u64, u64) {
    let total = dugite_ledger::validation::total_ex_units(tx);
    (total.mem, total.steps)
}

/// Haskell's `sizeTxF` of a tx whose wire encoding is `wire_size` bytes: from Alonzo,
/// `toCBORForSizeComputation`, the 3-element `[body, wits, aux]` without the `isValid` flag
/// (cardano-ledger `Alonzo/Tx.hs` L377-385, L492-496), i.e. one byte less than the 4-element
/// wire form. The same measure the LEDGER rule checks against `maxTxSize`
/// ([`dugite_ledger::validation::fee_tx_size`]).
pub fn size_tx_f(tx: &Transaction, wire_size: u64) -> u64 {
    dugite_ledger::validation::fee_tx_size(tx, wire_size)
}

/// `txInBlockSize`: the byte dimension of a tx's measure, `sizeTxF + perTxOverhead`.
pub fn tx_in_block_size(tx: &Transaction, wire_size: u64) -> u64 {
    size_tx_f(tx, wire_size).saturating_add(PER_TX_OVERHEAD)
}

/// `txMeasurePhase1`: the tx's bytes (`txInBlockSize`) and, from Alonzo, its `ExUnits`
/// (`txMeasureAlonzo`). `wire_size` is the length of the tx's wire encoding; the size judged
/// and charged is `sizeTxF` ([`size_tx_f`]).
///
/// The failures accumulate as Haskell's applicative `Validation` does (`txMeasureAlonzo`,
/// ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Mempool.hs` L635-656): a tx both over
/// `maxTxSize` and over `maxTxExUnits` reports both, size first.
pub fn measure_phase1(
    tx: &Transaction,
    wire_size: u64,
    pp: &ProtocolParameters,
    era: Era,
) -> Result<TxMeasure, Vec<ValidationError>> {
    let size = size_tx_f(tx, wire_size);
    let mut errors = Vec::new();
    if size > pp.max_tx_size {
        errors.push(ValidationError::TxTooLarge {
            maximum: pp.max_tx_size,
            actual: size,
        });
    }
    let (ex_mem, ex_steps) = if era >= Era::Alonzo {
        let (mem, steps) = tx_total_ex_units(tx);
        if mem > pp.max_tx_ex_units.mem || steps > pp.max_tx_ex_units.steps {
            errors.push(ValidationError::ExUnitsExceeded {
                total_mem: mem,
                total_steps: steps,
                max_mem: pp.max_tx_ex_units.mem,
                max_steps: pp.max_tx_ex_units.steps,
            });
        }
        (mem, steps)
    } else {
        (0, 0)
    };
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(TxMeasure {
        bytes: size.saturating_add(PER_TX_OVERHEAD),
        ex_mem,
        ex_steps,
        ref_scripts_bytes: 0,
    })
}

/// `txMeasurePhase2`: from Conway, the bytes of the reference scripts the tx's spending and
/// reference inputs carry (`txNonDistinctRefScriptsSize`) in `utxo`, the ledger state the
/// mempool's transactions have been applied to. `Ok(0)` before Conway.
///
/// Unlike the LEDGER rule's `validateRefScriptSize`, this applies whatever the tx's `isValid`
/// flag says: `txMeasureRefScripts` does not read it.
pub fn measure_ref_scripts(
    tx: &Transaction,
    utxo: &dyn UtxoLookup,
    pp: &ProtocolParameters,
    era: Era,
) -> Result<u64, Box<ValidationError>> {
    let Some(limit) = max_ref_scripts_per_tx(pp, era) else {
        return Ok(0);
    };
    let size = ref_scripts_bytes(tx, utxo, era);
    if size > limit {
        return Err(Box::new(ValidationError::RefScriptsSizeTooBig {
            maximum: limit,
            actual: size,
        }));
    }
    Ok(size)
}

/// The reference-script dimension of the tx's measure, without the per-tx limit: from Conway,
/// `txNonDistinctRefScriptsSize` in `utxo` (from Dijkstra `batchNonDistinctRefScriptsSize`, over
/// every level); `0` before.
pub fn ref_scripts_bytes(tx: &Transaction, utxo: &dyn UtxoLookup, era: Era) -> u64 {
    if era < Era::Conway {
        return 0;
    }
    dugite_ledger::validation::total_ref_script_size(tx, utxo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mainnet_like() -> ProtocolParameters {
        let mut pp = ProtocolParameters::mainnet_defaults();
        pp.max_block_body_size = 90_112;
        pp.max_tx_size = 16_384;
        pp.max_block_ex_units.mem = 62_000_000;
        pp.max_block_ex_units.steps = 20_000_000_000;
        pp.max_tx_ex_units.mem = 16_500_000;
        pp.max_tx_ex_units.steps = 10_000_000_000;
        pp
    }

    #[test]
    fn conway_capacity_is_two_blocks_in_every_dimension() {
        let cap = compute_mempool_capacity(block_capacity(&mainnet_like(), Era::Conway), None);
        assert_eq!(
            cap,
            TxMeasure {
                bytes: 2 * (90_112 - 1024),
                ex_mem: 124_000_000,
                ex_steps: 40_000_000_000,
                ref_scripts_bytes: 2 * 1024 * 1024,
            }
        );
    }

    /// What cardano-node 12.0.1 reports for blocks of 65 536 bytes and the Leios parameters of
    /// its Dijkstra genesis: `query tx-mempool info` gives 25 294 848 bytes.
    #[test]
    fn a_unit_has_room_for_an_endorser_block_in_every_dimension() {
        let mut pp = mainnet_like();
        pp.max_block_body_size = 65_536;
        let endorser_block = TxMeasure {
            bytes: 12 * 1024 * 1024,
            ex_mem: 1,
            ex_steps: 2,
            ref_scripts_bytes: 3,
        };
        let unit = block_capacity(&pp, Era::Conway).plus(endorser_block);
        let two = TxMeasure {
            bytes: 25_294_848,
            ex_mem: 2 * 62_000_001,
            ex_steps: 2 * 20_000_000_002,
            ref_scripts_bytes: 2 * (1024 * 1024 + 3),
        };
        assert_eq!(compute_mempool_capacity(unit, None), two);
        let of = |bytes| compute_mempool_capacity(unit, Some(bytes)).bytes;
        assert_eq!(of(12_647_424), 12_647_424, "one unit");
        assert_eq!(of(12_647_425), 25_294_848);
    }

    #[test]
    fn eras_without_a_dimension_leave_it_unbounded() {
        let pp = mainnet_like();
        let babbage = compute_mempool_capacity(block_capacity(&pp, Era::Babbage), None);
        assert_eq!(babbage.ref_scripts_bytes, u64::MAX);
        assert_eq!(babbage.ex_steps, 40_000_000_000);
        let mary = compute_mempool_capacity(block_capacity(&pp, Era::Mary), None);
        assert_eq!((mary.ex_mem, mary.ex_steps), (u64::MAX, u64::MAX));
    }

    /// The limits on reference scripts are the ledger's, which reads Dijkstra's parameters 34 and
    /// 35; Conway has constants, and no era before it has a limit.
    #[test]
    fn reference_script_limits_are_those_of_the_ledger() {
        let mut pp = mainnet_like();
        let of = |pp: &ProtocolParameters, era| {
            let per_block = max_ref_scripts_per_block(pp, era);
            (per_block, max_ref_scripts_per_tx(pp, era))
        };
        assert_eq!(of(&pp, Era::Babbage), (None, None));
        assert_eq!(of(&pp, Era::Conway), (Some(1_048_576), Some(204_800)));
        let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
        let mut dijkstra = genesis.pparams;
        dijkstra.max_ref_script_size_per_block = 7_000;
        dijkstra.max_ref_script_size_per_tx = 3_000;
        pp.dijkstra = Some(dijkstra);
        assert_eq!(of(&pp, Era::Dijkstra), (Some(7_000), Some(3_000)));
        assert_eq!(block_capacity(&pp, Era::Dijkstra).ref_scripts_bytes, 7_000);
    }

    #[test]
    fn override_is_the_least_multiple_of_a_block_holding_that_many_bytes() {
        let block = block_capacity(&mainnet_like(), Era::Conway); // 89_088 bytes
        let one = |x| compute_mempool_capacity(block, Some(x)).bytes / block.bytes;
        assert_eq!(one(0), 1, "max 1");
        assert_eq!(one(1), 1);
        assert_eq!(one(89_088), 1);
        assert_eq!(one(89_089), 2);
        assert_eq!(one(3 * 89_088), 3);
        // `x + oneUnitBytes` overflows Word32: rounds down instead.
        assert_eq!(one(u32::MAX), u64::from(u32::MAX / 89_088));
        // Every dimension scales by the same count.
        let three = compute_mempool_capacity(block, Some(3 * 89_088));
        assert_eq!(three.ex_steps, 3 * 20_000_000_000);
        assert_eq!(three.ref_scripts_bytes, 3 * 1024 * 1024);
    }

    /// `sizeEndorserBlockReference`: the hash with its head, and the length as CBOR has it.
    #[test]
    fn a_reference_is_charged_what_it_takes() {
        let of = |bytes| {
            let tx = TxMeasure {
                bytes,
                ..TxMeasure::default()
            };
            EndorserBlockMeasure::of(tx).references
        };
        let lengths = [0, 23, 24, 255, 256, 65_535, 65_536, u64::from(u32::MAX)];
        assert_eq!(lengths.map(of), [35, 35, 36, 36, 37, 37, 39, 39]);
        let room = |max| EndorserBlockMeasure::capacity(TxMeasure::default(), max).references;
        assert_eq!([0, 4, 5, 6, 600_000].map(room), [0, 0, 0, 1, 599_995]);
    }

    /// The transactions of the block and those of the endorser block follow each other without a
    /// gap, and each limit of either ends it.
    #[test]
    fn what_does_not_fit_the_block_begins_the_endorser_block() {
        let tx = Transaction::empty_with_hash(dugite_primitives::hash::Hash32::ZERO);
        let fill = |block, endorser_block, measures: &[TxMeasure]| {
            let mut filling = Filling::new(block, endorser_block);
            let taken = measures
                .iter()
                .take_while(|m| filling.take(&tx, **m, Transaction::clone));
            let taken = taken.count();
            assert_eq!(taken, filling.len());
            let Chosen {
                block,
                endorser_block,
            } = filling.chosen;
            (block.len(), endorser_block.len())
        };
        let all = |n| TxMeasure {
            bytes: n,
            ex_mem: n,
            ex_steps: n,
            ref_scripts_bytes: n,
        };
        let room = |transactions, references| {
            Some(EndorserBlockMeasure {
                transactions,
                references,
            })
        };
        let wide = room(all(1_000), 1_000);
        // The last two would fit the block.
        let measures = [all(6), all(5), all(1), all(1)];
        assert_eq!(fill(all(10), wide, &measures), (1, 3));
        assert_eq!(fill(all(10), None, &measures), (1, 0));
        assert_eq!(fill(all(11), wide, &measures[..2]), (2, 0));
        assert_eq!(fill(all(0), wide, &measures), (0, 4));
        assert_eq!(fill(all(10), room(all(6), 1_000), &measures), (1, 2));
        assert_eq!(
            fill(all(10), room(all(1_000), 35 * 3 - 1), &measures),
            (1, 2)
        );
        let limits: [fn(&mut TxMeasure); 4] = [
            |m| m.bytes = 5,
            |m| m.ex_mem = 5,
            |m| m.ex_steps = 5,
            |m| m.ref_scripts_bytes = 5,
        ];
        for limit in limits {
            let mut narrow = all(1_000);
            limit(&mut narrow);
            assert_eq!(fill(narrow, None, &measures), (0, 0));
            assert_eq!(fill(all(10), room(narrow, 1_000), &measures), (1, 1));
        }
    }
}
