//! Every protocol parameter update and MIR certificate of a real chain, judged as a block from a
//! peer is: with full validation, on the ledger the chain gives.
//!
//! The genesis delegates' rules (`NonGenesisUpdatePPUP`, `PPUpdateWrongEpoch`, the MIR deadline and
//! quorum, the delegates' signatures) run only there. A replay applies its blocks without judging
//! them, so it says nothing about a rule that is too strict. Here a block with an update or a MIR
//! certificate is validated in full, and all others are only applied, which keeps the run short.
//! It ends with the first Conway block: the rules end with Babbage.
//!
//! It needs a preprod ImmutableDB, which is only read, and is `#[ignore]`d. To run it:
//!
//! ```text
//! DUGITE_PREPROD_DB=<dir with immutable/> [DUGITE_PREPROD_LAST_EPOCH=n] \
//!   cargo nextest run --release -p dugite-node --run-ignored only --no-capture \
//!   -E 'test(preprod_updates_and_mir_certificates)'
//! ```

use std::collections::BTreeMap;

use dugite_ledger::validation::checks_run::genesis_rule_counts;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::Block;
use dugite_primitives::era::Era;
use dugite_primitives::transaction::Certificate;

use super::real_chain_header_tests::{
    blocks_of, database, preprod_node, setting, PREPROD_BYRON_EPOCH_SLOTS,
};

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

/// The transactions of `block` with an update, and with a MIR certificate.
fn judged(block: &Block) -> (u64, u64) {
    let is_mir = |c: &Certificate| matches!(c, Certificate::MoveInstantaneousRewards { .. });
    let count = |f: &dyn Fn(&dugite_primitives::transaction::Transaction) -> bool| {
        block.transactions.iter().filter(|tx| f(tx)).count() as u64
    };
    (
        count(&|tx| tx.body.update.is_some()),
        count(&|tx| tx.body.certificates.iter().any(is_mir)),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a preprod ImmutableDB: set DUGITE_PREPROD_DB"]
async fn preprod_updates_and_mir_certificates_are_accepted() {
    let immutable = database();
    let last_epoch = setting("DUGITE_PREPROD_LAST_EPOCH", u64::MAX);

    let dir = tempfile::tempdir().expect("tempdir");
    let node = preprod_node(dir.path());
    let mut guard = node.ledger_state.write().await;
    let ledger: &mut LedgerState = &mut guard;

    // Per epoch: transactions with an update, and with a MIR certificate.
    let mut found: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    let mut update_blocks = Vec::new();
    let mut applied = 0u64;
    let mut reached_conway = false;
    for block in blocks_of(immutable) {
        if block.era >= Era::Conway {
            reached_conway = true;
            break;
        }
        let slot = block.slot().0;
        let epoch = ledger.epoch_of_slot(slot);
        if epoch > last_epoch {
            break;
        }
        let (updates, mirs) = judged(&block);
        let result = if updates + mirs > 0 {
            let of_epoch = found.entry(epoch).or_default();
            of_epoch.0 += updates;
            of_epoch.1 += mirs;
            if updates > 0 {
                update_blocks.push((epoch, block.block_number().0));
            }
            // The replay's decoder leaves the witnesses out.
            let cbor = block.raw_cbor.as_deref().expect("the bytes of the block");
            let full = dugite_serialization::decode_block_with_byron_epoch_length(
                cbor,
                PREPROD_BYRON_EPOCH_SLOTS,
            )
            .unwrap_or_else(|e| panic!("slot {slot}: {e}"));
            ledger.apply_block(&full, BlockValidationMode::ValidateAll)
        } else {
            ledger.apply_block(&block, BlockValidationMode::ApplyOnly)
        };
        result.unwrap_or_else(|e| panic!("slot {slot} (epoch {epoch}): refused: {e}"));
        applied += 1;
    }

    let counts = genesis_rule_counts();
    eprintln!("{applied} blocks applied; Conway reached: {reached_conway}");
    eprintln!("epoch: (transactions with an update, with a MIR certificate): {found:?}");
    eprintln!("{counts:?}");

    assert!(
        reached_conway || last_epoch != u64::MAX,
        "the database ends before Conway"
    );
    let known = UPDATES.iter().filter(|(epoch, _)| *epoch <= last_epoch);
    for update in known {
        assert!(update_blocks.contains(update), "{update:?} was not judged");
    }
    let (updates, mirs) = found
        .values()
        .fold((0, 0), |(u, m), of| (u + of.0, m + of.1));
    assert!(updates > 0, "no update was judged");
    // Every one was judged by every rule: none was skipped for want of what it reads.
    assert_eq!(counts.update_keys, updates);
    assert_eq!(counts.update_witnesses, updates);
    assert_eq!(counts.update_this_epoch + counts.update_next_epoch, updates);
    assert_eq!(counts.mir_quorum, mirs);
    // Per certificate, and a transaction may have several.
    assert!(counts.mir_pots >= mirs, "{counts:?}");
    assert!(counts.mir_deadline >= mirs);
}
