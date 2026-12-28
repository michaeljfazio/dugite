//! What a block changes comes back from its delta: after a switch of fork the node rebuilds the
//! state from its anchor and the deltas (`LedgerSeq`), and has to have what a node has that saw
//! only the blocks of that fork.
//!
//! Compared as the ledger snapshot has it, without the UTxO set: every field of the state, one
//! block for each kind of transaction. Among them are the VRF keys in use, by which a pool
//! registration is judged.

#[path = "common/cert_block.rs"]
mod cert_block;

use cert_block::{ledger, next_block, Size, KINDS};
use dugite_ledger::ledger_seq::apply_delta_to_state;
use dugite_ledger::state::snapshot_format::LedgerStateSnapshot;
use dugite_ledger::state::{BlockValidationMode, LedgerState};

/// The VRF keys in use, and everything.
fn without_utxo(state: &LedgerState) -> [Vec<u8>; 2] {
    let mut view = LedgerStateSnapshot::from(state);
    view.utxo_set = Default::default();
    [
        bincode::serialize(&view.vrf_key_hashes).unwrap(),
        bincode::serialize(&view).unwrap(),
    ]
}

#[test]
fn the_delta_of_a_block_gives_the_state_after_it() {
    for (kind, transaction) in KINDS {
        let mut state = ledger(Size::uniform(60));
        let mut restored = state.clone();
        let block = next_block(&state, vec![transaction(3)]);
        let delta = state
            .apply_block_with_delta(&block, BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
        apply_delta_to_state(&mut restored, &delta);
        let (ours, theirs) = (without_utxo(&restored), without_utxo(&state));
        assert!(ours[0] == theirs[0], "{kind}: the VRF keys in use");
        assert!(ours[1] == theirs[1], "{kind}");
    }
}
