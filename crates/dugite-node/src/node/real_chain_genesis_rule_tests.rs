//! Every protocol parameter update and MIR certificate of a real chain, judged as a block from a
//! peer is: with full validation, on the ledger the chain gives.
//!
//! The genesis delegates' rules (`NonGenesisUpdatePPUP`, `PPUpdateWrongEpoch`, the MIR deadline and
//! quorum, the delegates' signatures) run only there. A replay applies its blocks without judging
//! them, so it says nothing about a rule that is too strict. Here a block with an update or a MIR
//! certificate is validated in full, and all others are only applied, which keeps the run short.
//! It ends with the first Conway block: the rules end with Babbage.
//!
//! Preprod has updates and no MIR certificate; mainnet has [`MAINNET_MIRS`], from epoch 208 on.
//! There the ledger's pots are compared with the chain's before the first certificate of an epoch
//! is judged, so that a wrong pot and a wrong rule fail apart.
//!
//! These need an ImmutableDB from genesis, which is only read, and are `#[ignore]`d. To run them:
//!
//! ```text
//! DUGITE_PREPROD_DB=<dir with immutable/> [DUGITE_PREPROD_LAST_EPOCH=n] \
//!   cargo nextest run --release -p dugite-node --run-ignored only --no-capture \
//!   -E 'test(preprod_updates_and_mir_certificates)'
//! DUGITE_MAINNET_IMMUTABLE=<db>/immutable \
//!   cargo nextest run --release -p dugite-node --run-ignored only --no-capture \
//!   -E 'test(mainnet_mir_certificates_of_the_stored_blocks)'
//! ```
//!
//! [`every_mainnet_mir_certificate_is_accepted_with_the_pots_of_its_epoch`] needs no blocks. It
//! takes the transactions from a file, one JSON object a line in chain order:
//! `{"epoch", "slot", "block", "cbor"}`, the last the hex of Koios' `tx_cbor`. It judges them on a
//! ledger that is GIVEN the pots and the protocol version of the epoch, and has the genesis
//! delegates of the genesis file. It says nothing about the pots dugite computes:
//!
//! ```text
//! DUGITE_MAINNET_MIRS=<file> cargo nextest run --release -p dugite-node --run-ignored only \
//!   --no-capture -E 'test(every_mainnet_mir_certificate)'
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;

use dugite_ledger::validation::checks_run::genesis_rule_counts;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_ledger::{BlockValidationMode, LedgerState, ValidationError};
use dugite_primitives::block::{
    Block, BlockHeader, HeaderProtocol, OperationalCert, Point, ProtocolVersion, Tip, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{Certificate, MIRSource, Transaction};
use dugite_primitives::value::Lovelace;

use super::real_chain_header_tests::{blocks_of, database, node_of, setting, BYRON_EPOCH_SLOTS};

/// The blocks with an update before Conway, as `(epoch, block number)`: Koios `param_updates` for
/// preprod, read on 2026-12-23. The ones of epochs 26 and 100 came after the voting deadline.
const UPDATES: [(u64, u64); 13] = [
    (4, 50),
    (5, 21_655),
    (6, 43_245),
    (8, 86_474),
    (11, 151_070),
    (12, 172_525),
    (26, 173_490),
    (50, 603_898),
    (50, 603_965),
    (50, 604_166),
    (50, 604_455),
    (100, 1_498_596),
    (162, 2_609_838),
];

/// The MIR certificates of one epoch of mainnet.
struct EpochMirs {
    epoch: u64,
    protocol_major: u64,
    /// Transactions, each with one certificate.
    count: u64,
    last_slot: u64,
    /// Reserves and treasury during the epoch, in lovelace.
    pots: [u64; 2],
    /// What the certificates pay from the reserves and from the treasury.
    paid: [i128; 2],
}

const fn mirs(
    epoch: u64,
    protocol_major: u64,
    count: u64,
    last_slot: u64,
    pots: [u64; 2],
    paid: [i128; 2],
) -> EpochMirs {
    EpochMirs {
        epoch,
        protocol_major,
        count,
        last_slot,
        pots,
        paid,
    }
}

/// Every MIR certificate of mainnet, from Koios on 2026-12-23: the certificates and slots from
/// `tx_info`, the pots from `totals`, the version from `epoch_params`. `totals` begins with epoch
/// 209, so the pots of 208 are its 209's with what the certificates of 208 paid put back:
/// 13,286,160,713,028,443 + 8,332,813,711,755 + 593,529,326,186,446, the treasury being empty.
const MAINNET_MIRS: [EpochMirs; 18] = [
    mirs(
        208,
        2,
        115,
        4_592_300,
        [13_888_022_852_926_644, 0],
        [593_529_326_186_446, 0],
    ),
    mirs(
        241,
        3,
        1,
        18_832_612,
        [13_001_889_545_532_991, 255_497_935_879_168],
        [0, 2_000_000_000_000],
    ),
    mirs(
        242,
        3,
        9,
        19_284_008,
        [12_977_832_637_176_786, 261_254_564_022_929],
        [0, 109_988_946_315],
    ),
    mirs(
        247,
        3,
        1,
        21_491_996,
        [12_856_514_256_368_052, 299_811_858_331_381],
        [0, 1_531_956_174],
    ),
    mirs(
        271,
        4,
        2,
        31_782_565,
        [12_295_113_815_583_721, 477_865_672_126_854],
        [1_238_432_822_150, 0],
    ),
    mirs(
        278,
        4,
        112,
        34_815_040,
        [12_132_264_814_197_796, 528_893_184_223_406],
        [0, 5_475_137_051_833],
    ),
    mirs(
        285,
        4,
        322,
        37_922_131,
        [11_972_182_166_198_574, 573_642_248_264_697],
        [32_851_678_092, 0],
    ),
    mirs(
        297,
        5,
        1,
        43_103_309,
        [11_705_653_358_398_389, 657_738_963_676_591],
        [600_000_000, 0],
    ),
    mirs(
        298,
        6,
        159,
        43_434_445,
        [11_684_019_538_729_705, 664_536_270_685_807],
        [318_199_980_000_000, 106_371_219_236],
    ),
    mirs(
        300,
        6,
        219,
        44_475_623,
        [11_323_054_368_200_473, 677_910_511_293_920],
        [0, 262_056_760_507],
    ),
    mirs(
        320,
        6,
        1,
        52_949_279,
        [10_914_331_394_835_612, 806_985_387_511_233],
        [0, 7_619_047_000_000],
    ),
    mirs(
        322,
        6,
        37,
        53_897_068,
        [10_875_612_782_714_797, 811_794_260_532_363],
        [0, 1_139_623_841_503],
    ),
    mirs(
        341,
        6,
        35,
        62_005_852,
        [10_506_491_829_002_854, 927_231_126_863_356],
        [0, 32_917_616_075_497],
    ),
    mirs(
        374,
        7,
        44,
        76_370_755,
        [9_879_803_953_263_264, 1_090_284_059_434_660],
        [0, 39_432_064_006_444],
    ),
    mirs(
        409,
        8,
        1,
        91_481_833,
        [9_255_427_816_188_677, 1_247_455_873_909_450],
        [0, 8_931_404_863_383],
    ),
    mirs(
        441,
        8,
        1,
        105_301_658,
        [8_755_712_247_133_776, 1_409_557_056_505_625],
        [0, 50_000_000_000_000],
    ),
    mirs(
        471,
        8,
        1,
        118_171_013,
        [8_314_145_263_148_908, 1_510_300_484_886_250],
        [0, 52_140_000_000_000],
    ),
    mirs(
        495,
        8,
        1,
        128_476_885,
        [7_978_730_256_074_581, 1_574_019_542_289_399],
        [0, 102_140_000_000_000],
    ),
];

/// The transactions of `block` with an update, and with a MIR certificate.
fn judged(block: &Block) -> (u64, u64) {
    let is_mir = |c: &Certificate| matches!(c, Certificate::MoveInstantaneousRewards { .. });
    let count = |f: &dyn Fn(&Transaction) -> bool| {
        block.transactions.iter().filter(|tx| f(tx)).count() as u64
    };
    (
        count(&|tx| tx.body.update.is_some()),
        count(&|tx| tx.body.certificates.iter().any(is_mir)),
    )
}

/// What a replay met.
struct Replayed {
    /// Per epoch: transactions with an update, and with a MIR certificate.
    found: BTreeMap<u64, (u64, u64)>,
    /// The blocks with an update, as `(epoch, block number)`.
    update_blocks: Vec<(u64, u64)>,
    reached_conway: bool,
}

/// Apply `blocks` to `ledger` up to Conway or the end of `last_epoch`: those with an update or a
/// MIR certificate with full validation. `on_epoch` sees the ledger after the first block of
/// each epoch.
fn replay(
    ledger: &mut LedgerState,
    blocks: impl IntoIterator<Item = Block>,
    last_epoch: u64,
    mut on_epoch: impl FnMut(u64, &LedgerState),
) -> Replayed {
    let mut replayed = Replayed {
        found: BTreeMap::new(),
        update_blocks: Vec::new(),
        reached_conway: false,
    };
    let mut applied = 0u64;
    let mut seen = None;
    for block in blocks {
        if block.era >= Era::Conway {
            replayed.reached_conway = true;
            break;
        }
        let slot = block.slot().0;
        let epoch = ledger.epoch_of_slot(slot);
        if epoch > last_epoch {
            break;
        }
        let (updates, mirs) = judged(&block);
        let result = if updates + mirs > 0 {
            let of_epoch = replayed.found.entry(epoch).or_default();
            of_epoch.0 += updates;
            of_epoch.1 += mirs;
            if updates > 0 {
                replayed.update_blocks.push((epoch, block.block_number().0));
            }
            // The replay's decoder leaves the witnesses out.
            let cbor = block.raw_cbor.as_deref().expect("the bytes of the block");
            let full =
                dugite_serialization::decode_block_with_byron_epoch_length(cbor, BYRON_EPOCH_SLOTS)
                    .unwrap_or_else(|e| panic!("slot {slot}: {e}"));
            ledger.apply_block(&full, BlockValidationMode::ValidateAll)
        } else {
            ledger.apply_block(&block, BlockValidationMode::ApplyOnly)
        };
        result.unwrap_or_else(|e| panic!("slot {slot} (epoch {epoch}): refused: {e}"));
        applied += 1;
        if seen != Some(epoch) {
            seen = Some(epoch);
            on_epoch(epoch, ledger);
        }
    }
    eprintln!(
        "{applied} blocks applied; Conway reached: {}",
        replayed.reached_conway
    );
    eprintln!(
        "epoch: (transactions with an update, with a MIR certificate): {:?}",
        replayed.found
    );
    replayed
}

/// Every update and MIR certificate was judged by every rule: none was skipped for want of what
/// the rule reads. Returns how many transactions had an update, and a MIR certificate.
fn every_rule_ran(replayed: &Replayed) -> (u64, u64) {
    let counts = genesis_rule_counts();
    eprintln!("{counts:?}");
    let (updates, mirs) = replayed
        .found
        .values()
        .fold((0, 0), |(u, m), of| (u + of.0, m + of.1));
    assert_eq!(counts.update_keys, updates);
    assert_eq!(counts.update_witnesses, updates);
    assert_eq!(counts.update_this_epoch + counts.update_next_epoch, updates);
    assert_eq!(counts.mir_quorum, mirs);
    // Per certificate, and a transaction may have several.
    assert!(counts.mir_pots >= mirs, "{counts:?}");
    assert!(counts.mir_deadline >= mirs);
    (updates, mirs)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a preprod ImmutableDB: set DUGITE_PREPROD_DB"]
async fn preprod_updates_and_mir_certificates_are_accepted() {
    let immutable = database();
    let last_epoch = setting("DUGITE_PREPROD_LAST_EPOCH", u64::MAX);

    let dir = tempfile::tempdir().expect("tempdir");
    let node = node_of("preprod", dir.path());
    let mut ledger = node.ledger_state.write().await;
    let replayed = replay(&mut ledger, blocks_of(immutable), last_epoch, |_, _| {});

    assert!(
        replayed.reached_conway || last_epoch != u64::MAX,
        "the database ends before Conway"
    );
    let known = UPDATES.iter().filter(|(epoch, _)| *epoch <= last_epoch);
    for update in known {
        assert!(
            replayed.update_blocks.contains(update),
            "{update:?} was not judged"
        );
    }
    let (updates, _) = every_rule_ran(&replayed);
    assert!(updates > 0, "no update was judged");
}

/// The rules on the ledger's own pots. How much this covers is how far the blocks reach: they
/// must hold all of epoch 208's certificates, and a later epoch counts once all of its are there.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a mainnet ImmutableDB from genesis: set DUGITE_MAINNET_IMMUTABLE"]
async fn mainnet_mir_certificates_of_the_stored_blocks_are_accepted() {
    let immutable = std::env::var_os("DUGITE_MAINNET_IMMUTABLE")
        .map(PathBuf::from)
        .expect("NOT RUN: set DUGITE_MAINNET_IMMUTABLE to a mainnet immutable/");
    assert!(immutable.is_dir(), "NOT RUN: {immutable:?} is no directory");

    let dir = tempfile::tempdir().expect("tempdir");
    let node = node_of("mainnet", dir.path());
    assert_eq!(node.byron_epoch_length, BYRON_EPOCH_SLOTS);
    let mut ledger = node.ledger_state.write().await;
    let mut pots_compared = Vec::new();
    let replayed = replay(
        &mut ledger,
        blocks_of(immutable),
        u64::MAX,
        |epoch, ledger| {
            if let Some(known) = MAINNET_MIRS.iter().find(|known| known.epoch == epoch) {
                assert_eq!(
                    [ledger.epochs.reserves.0, ledger.epochs.treasury.0],
                    known.pots,
                    "STEP 1, the pots: reserves and treasury of epoch {epoch}"
                );
                pots_compared.push(epoch);
            }
        },
    );
    let tip = ledger.tip.point.slot().map_or(0, |slot| slot.0);
    let complete: Vec<&EpochMirs> = MAINNET_MIRS
        .iter()
        .take_while(|known| known.last_slot <= tip)
        .collect();
    eprintln!("the blocks end with slot {tip}; the pots are the chain's in {pots_compared:?}");
    assert!(
        !complete.is_empty(),
        "NOT RUN: the blocks end with slot {tip}, before the MIR certificates of epoch 208 do"
    );
    for known in complete {
        assert!(pots_compared.contains(&known.epoch));
        let mirs = replayed.found.get(&known.epoch).map(|of| of.1);
        assert_eq!(
            mirs,
            Some(known.count),
            "certificates of epoch {}",
            known.epoch
        );
    }
    every_rule_ran(&replayed);
}

/// One line of the file in `DUGITE_MAINNET_MIRS`.
#[derive(serde::Deserialize)]
struct StoredMir {
    epoch: u64,
    slot: u64,
    block: u64,
    cbor: String,
}

/// A block of `tx` alone, on the tip that [`stands_before`] gives.
fn block_of(mir: &StoredMir, era: Era, protocol_major: u64, tx: Transaction) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: if era >= Era::Babbage {
                HeaderProtocol::Praos
            } else {
                HeaderProtocol::TPraos
            },
            prev_nonce: None,
            block_number: BlockNo(mir.block),
            slot: SlotNo(mir.slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: protocol_major,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era,
        raw_cbor: None,
        byron: None,
    }
}

/// Make the tip of `ledger` the block before the one of `mir`.
fn stands_before(ledger: &mut LedgerState, mir: &StoredMir) {
    ledger.tip = Tip {
        point: Point::Specific(SlotNo(mir.slot - 1), Hash32::ZERO),
        block_number: BlockNo(mir.block - 1),
    };
}

fn is_mir_error(error: &ValidationError) -> bool {
    matches!(
        error,
        ValidationError::MIRCertificateTooLateInEpoch { .. }
            | ValidationError::MIRInsufficientGenesisSigs { .. }
            | ValidationError::InsufficientForInstantaneousRewards { .. }
            | ValidationError::InsufficientForTransferDELEG { .. }
            | ValidationError::MIRTransferNotCurrentlyAllowed
            | ValidationError::MIRNegativesNotCurrentlyAllowed
            | ValidationError::MIRProducesNegativeUpdate { .. }
            | ValidationError::MIRNegativeTransfer { .. }
    )
}

/// What the MIR rules say about `tx` on `ledger` as it is.
fn mir_verdict(
    ledger: &LedgerState,
    slot: u64,
    tx: &Transaction,
    size: usize,
) -> Vec<ValidationError> {
    let result = validate_transaction_with_context(
        tx,
        &ledger.utxo.utxo_set,
        &ledger.epochs.protocol_params,
        slot,
        size as u64,
        None,
        ledger.mempool_validation_context(),
    );
    let mut errors = result.err().unwrap_or_default();
    errors.retain(is_mir_error);
    errors
}

/// The last certificate of an epoch is accepted when its pot holds just what the epoch pays out
/// of it, and refused when the pot holds one lovelace less.
fn the_pot_of_the_last_one_decides(
    ledger: &mut LedgerState,
    known: &EpochMirs,
    slot: u64,
    tx: &Transaction,
    size: usize,
) {
    let from_treasury = tx.body.certificates.iter().any(|c| {
        matches!(
            c,
            Certificate::MoveInstantaneousRewards {
                source: MIRSource::Treasury,
                ..
            }
        )
    });
    let paid = u64::try_from(known.paid[usize::from(from_treasury)]).expect("an amount");
    let mut with_pot = |amount: u64| {
        let mut pots = known.pots;
        pots[usize::from(from_treasury)] = amount;
        [ledger.epochs.reserves, ledger.epochs.treasury] = pots.map(Lovelace);
        mir_verdict(ledger, slot, tx, size)
    };
    let enough = with_pot(paid);
    let short = with_pot(paid - 1);
    [ledger.epochs.reserves, ledger.epochs.treasury] = known.pots.map(Lovelace);
    assert!(enough.is_empty(), "epoch {}: {enough:?}", known.epoch);
    assert!(
        matches!(
            short[..],
            [ValidationError::InsufficientForInstantaneousRewards { .. }]
        ),
        "epoch {}: {short:?}",
        known.epoch
    );
}

/// The certificates of mainnet's 18 epochs with one, each judged after the earlier ones of its
/// epoch went through block application.
///
/// Only the MIR rules' verdicts count here: the ledger has none of the transactions' inputs.
/// [`the_pot_of_the_last_one_decides`] shows that the pots and the earlier certificates are read.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs mainnet's MIR transactions: set DUGITE_MAINNET_MIRS"]
async fn every_mainnet_mir_certificate_is_accepted_with_the_pots_of_its_epoch() {
    let file = std::env::var_os("DUGITE_MAINNET_MIRS")
        .expect("NOT RUN: set DUGITE_MAINNET_MIRS to the file of the transactions");
    let mut stored: BTreeMap<u64, Vec<StoredMir>> = BTreeMap::new();
    for line in std::fs::read_to_string(file).expect("the file").lines() {
        let mir: StoredMir = serde_json::from_str(line).expect("a line of the file");
        stored.entry(mir.epoch).or_default().push(mir);
    }
    let epochs: Vec<u64> = MAINNET_MIRS.iter().map(|known| known.epoch).collect();
    assert_eq!(stored.keys().copied().collect::<Vec<_>>(), epochs);

    let dir = tempfile::tempdir().expect("tempdir");
    let node = node_of("mainnet", dir.path());
    let mut guard = node.ledger_state.write().await;
    let ledger: &mut LedgerState = &mut guard;
    let (mut judged, mut probed) = (0u64, 0u64);
    let mut refused = Vec::new();
    for known in &MAINNET_MIRS {
        let of_epoch = &stored[&known.epoch];
        assert_eq!(of_epoch.len() as u64, known.count);
        assert_eq!(of_epoch.last().map(|mir| mir.slot), Some(known.last_slot));

        let era = Era::from_protocol_major(known.protocol_major);
        ledger.era = era;
        ledger.epoch = EpochNo(known.epoch);
        ledger.epochs.protocol_params.protocol_version_major = known.protocol_major;
        [ledger.epochs.reserves, ledger.epochs.treasury] = known.pots.map(Lovelace);
        ledger.certs.pending_mir_reserves.clear();
        ledger.certs.pending_mir_treasury.clear();

        for (i, mir) in of_epoch.iter().enumerate() {
            let slot = mir.slot;
            assert_eq!(ledger.epoch_of_slot(slot), known.epoch);
            let cbor = hex::decode(&mir.cbor).expect("hex");
            let tx = dugite_serialization::decode_transaction_for_era(era, &cbor)
                .unwrap_or_else(|e| panic!("slot {slot}: {e}"));
            stands_before(ledger, mir);
            for error in mir_verdict(ledger, slot, &tx, cbor.len()) {
                refused.push(format!("epoch {} slot {slot}: {error}", known.epoch));
            }
            judged += 1;
            let is_last = i + 1 == of_epoch.len();
            if is_last {
                probed += 1;
                the_pot_of_the_last_one_decides(ledger, known, slot, &tx, cbor.len());
            }
            let block = block_of(mir, era, known.protocol_major, tx.clone());
            ledger
                .apply_block(&block, BlockValidationMode::ApplyOnly)
                .unwrap_or_else(|e| panic!("slot {slot}: {e}"));
            if is_last {
                let paid = [
                    &ledger.certs.pending_mir_reserves,
                    &ledger.certs.pending_mir_treasury,
                ]
                .map(|pot| pot.values().sum::<i128>());
                assert_eq!(paid, known.paid, "paid in epoch {}", known.epoch);
            }
        }
    }
    let counts = genesis_rule_counts();
    eprintln!("{judged} certificates judged; {counts:?}");
    assert!(
        refused.is_empty(),
        "{} refused: {refused:#?}",
        refused.len()
    );
    assert_eq!(judged, 1_062);
    let verdicts = judged + 2 * probed;
    assert_eq!(
        (counts.mir_quorum, counts.mir_deadline, counts.mir_pots),
        (verdicts, verdicts, verdicts)
    );
}
