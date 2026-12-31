//! Apply an ImpSpec signal through dugite's production entry points.
//!
//! * The state is built by `LedgerState::from_haskell_snapshot` — the function
//!   `mithril-import` runs after `decode_state_file` — followed by the same
//!   genesis-derived configuration calls the node's
//!   `import_haskell_ledger_snapshot` makes, with the ImpSpec genesis values
//!   (see `imp_state`'s module doc). The UTxO is inserted the way the node
//!   inserts a tables blob.
//! * The one call of the import left out is the one that takes over the reward
//!   update `nesRu`. With it, the updated non-myopic record of `st_out` would be
//!   a copy of the one in `st`; without it, dugite computes the likelihoods, and
//!   they are compared. [`import_state`] makes the call on a copy, which must
//!   succeed.
//! * Both rules go through `LedgerState::apply_block` in
//!   `BlockValidationMode::ValidateAll`, the path every block (network,
//!   forged, replayed) takes. `process_epoch_transition` is documented as
//!   test-only and is NOT used.
//!   * LEDGER: one block holding the transaction, at the vector's slot.
//!   * NEWEPOCH: one empty block at the first slot of the signal epoch, which is
//!     what drives dugite's epoch-boundary path.
//!
//! ## A block is not a bare rule
//!
//! `apply_block` also runs steps Haskell's LEDGER / NEWEPOCH rules do not:
//! the TICK-time pparam prediction, block-body limits (`BBODY`), nonce
//! evolution and the tip update. Those are the effects `project::NOT_COMPARED`
//! excludes or the comparison does not read; nothing here re-implements a rule.

use std::sync::Arc;

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::genesis::DijkstraGenesis;
use dugite_primitives::hash::Hash32;
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::{BlockNo, SlotNo};

use crate::upstream::ledger_rules_replay::imp_state::{
    reconstruct_tip_slot, to_haskell_ledger_state, ImpState, RuleKind, IMP_ACTIVE_SLOTS_COEFF,
    IMP_EPOCH_LENGTH, IMP_MAX_LOVELACE_SUPPLY, IMP_SECURITY_PARAM, IMP_SLOT_LENGTH_MS,
    IMP_SYSTEM_START_MS,
};
use crate::upstream::ledger_rules_replay::vector::ImpVector;

/// Tip hash the imported ledger starts at; the harness block's `prev_hash`.
const TIP_HASH: [u8; 32] = [0xA0; 32];
/// `sgNetworkMagic` of the ImpSpec genesis.
const IMP_NETWORK_MAGIC: u64 = 123_456;

/// Build dugite's ledger state from a decoded ImpSpec state.
///
/// An error is the import's refusal of the state's reward update: it does not
/// follow from the rest of the state as dugite computes it.
pub fn import_state(imp: ImpState) -> Result<(LedgerState, Option<u64>), String> {
    let ImpState {
        kind,
        nes,
        utxo,
        env_slot,
        ..
    } = imp;
    // The tip position only matters for `finalise_genesis_derived_windows`
    // (reward-pulser flag) and the block connection below.
    let tip_slot = match kind {
        RuleKind::Ledger => env_slot.unwrap_or(0).saturating_sub(1),
        RuleKind::NewEpoch => reconstruct_tip_slot(nes.epoch.0, nes.reward_update.is_some()),
    };
    let hs = to_haskell_ledger_state(nes, tip_slot, Hash32::from_bytes(TIP_HASH));
    let mut state = LedgerState::from_haskell_snapshot(&hs);

    // Genesis-derived configuration, in the node's order.
    state.set_epoch_length(IMP_EPOCH_LENGTH, IMP_SECURITY_PARAM);
    state.set_slot_config(SlotConfig {
        zero_time: IMP_SYSTEM_START_MS,
        zero_slot: 0,
        slot_length: IMP_SLOT_LENGTH_MS,
        safe_zone_horizon_slot: None,
    });
    state.set_update_quorum(5);
    state.set_shelley_transition(0, 0, IMP_NETWORK_MAGIC);
    state.epochs.protocol_params.active_slots_coeff = IMP_ACTIVE_SLOTS_COEFF.clone();
    state.epochs.prev_protocol_params.active_slots_coeff = IMP_ACTIVE_SLOTS_COEFF.clone();
    state.finalise_genesis_derived_windows();
    state.node_network = Some(NetworkId::Testnet);
    // Haskell runs the NEWEPOCH rule alone, which stays in Conway also when it enacts protocol
    // version 12. dugite's boundary is the node's: it goes on into Dijkstra, and its translation
    // needs the genesis of that era, as the node has it. `without_the_translation` takes it back.
    state.dijkstra_genesis = Some(Arc::new(DijkstraGenesis::shipped_for_tests()));
    state.max_lovelace_supply = IMP_MAX_LOVELACE_SUPPLY;

    if kind == RuleKind::NewEpoch {
        state
            .clone()
            .import_reward_update(hs.new_epoch_state.reward_update.as_ref())
            .map_err(|e| format!("import refused: {e}"))?;
    }

    for (i, o) in utxo {
        state.utxo.utxo_set.insert(i, o);
    }
    Ok((state, env_slot))
}

fn block(slot: u64, txs: Vec<dugite_primitives::transaction::Transaction>) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([0xB1; 32]),
            prev_hash: Hash32::from_bytes(TIP_HASH),
            // Empty issuer: no pool is credited with the block.
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(2),
            slot: SlotNo(slot),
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
                major: 11,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: txs,
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Outcome of applying a signal.
pub enum Applied {
    /// dugite's `apply_block` accepted; the post state.
    Accepted(Box<LedgerState>),
    /// `apply_block` returned an error; its class. This is dugite refusing the
    /// block, which is a verdict.
    Rejected(String),
    /// The harness could not run the signal (panic). Never a verdict: it is
    /// neither a match nor a recordable divergence.
    Harness(String),
    /// dugite's WIRE decoder refused the transaction. This is not a harness
    /// fault by itself, but it is not a verdict either: `replay` turns it into
    /// [`Verdict::DecodeReject`](super::replay::Verdict::DecodeReject) only where
    /// Haskell rejected the signal, and into a harness error where Haskell
    /// accepted it (a dugite false reject). The decode error's text.
    TxDecodeRejected(String),
}

/// dugite's validator verdict for a transaction, with its error list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidatorVerdict {
    /// `ValidationError` variant names, in the order raised.
    pub classes: Vec<String>,
    /// The same errors, `Display`ed (values included), for the evidence trail.
    pub details: Vec<String>,
}

impl ValidatorVerdict {
    pub fn accepts(&self) -> bool {
        self.classes.is_empty()
    }
    /// Sorted, de-duplicated variant names, `+`-joined; `ok` when it accepts.
    pub fn class_string(&self) -> String {
        if self.accepts() {
            return "ok".into();
        }
        let mut c = self.classes.clone();
        c.sort();
        c.dedup();
        c.join("+")
    }
}

/// What a LEDGER signal did.
pub struct LedgerRun {
    /// The validator's verdict on the pre-state (`None` if the harness could not
    /// obtain one).
    pub validator: Option<ValidatorVerdict>,
    pub applied: Applied,
}

/// Apply a LEDGER signal (a `Tx`) to `state`.
///
/// The accept/reject verdict is the VALIDATOR's, run on the imported pre-state
/// with the ledger's own `mempool_validation_context()` (the single source of
/// truth the block path and N2C submission share). It is NOT taken from
/// `apply_block`: for a confirmed block `apply_block(ValidateAll)` logs a
/// Phase-1 failure and applies the transaction anyway (#1131), so its `Ok` says
/// nothing about validity. `apply_block` supplies only the post-state.
pub fn apply_ledger(mut state: LedgerState, vec: &ImpVector, env_slot: Option<u64>) -> LedgerRun {
    // `Tx era` is `array(4) [body, witnesses, isValid, auxiliary_data]`.
    let tx = match dugite_serialization::decode_transaction(6, &vec.sig_cbor) {
        Ok(tx) => tx,
        Err(e) => {
            return LedgerRun {
                validator: None,
                applied: Applied::TxDecodeRejected(e.to_string()),
            }
        }
    };
    let slot = env_slot.unwrap_or(0);

    let validator = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = state.mempool_validation_context();
        let tx_size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
        dugite_ledger::validation::validate_transaction_with_context(
            &tx,
            &state.utxo.utxo_set,
            &state.epochs.protocol_params,
            slot,
            tx_size,
            Some(&state.slot_config),
            ctx,
        )
    }));
    let validator = match validator {
        Ok(Ok(())) => ValidatorVerdict::default(),
        Ok(Err(errs)) => ValidatorVerdict {
            classes: errs.iter().map(variant_name).collect(),
            details: errs.iter().map(|e| e.to_string()).collect(),
        },
        Err(p) => {
            return LedgerRun {
                validator: None,
                applied: Applied::Harness(format!("validator panicked: {}", panic_message(&p))),
            }
        }
    };

    let applied = run(&mut state, &block(slot, vec![tx]));
    LedgerRun {
        validator: Some(validator),
        applied,
    }
}

/// The leading identifier of a value's `Debug` output: the enum variant name.
fn variant_name<T: std::fmt::Debug>(v: &T) -> String {
    format!("{v:?}")
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Apply a NEWEPOCH signal (an `EpochNo`) to `state`.
pub fn apply_newepoch(mut state: LedgerState, signal_epoch: u64) -> Applied {
    // The NEWEPOCH rule under test has no block, so the tick carries the era the
    // ledger itself says the boundary adopts. A fixed Conway tag is rejected as
    // `WrongBlockEra` once the imported pulser enacts a hard fork at this
    // boundary, which is a verdict on the harness's block and not on the rule.
    let mut b = block(signal_epoch * IMP_EPOCH_LENGTH, vec![]);
    b.era = state.era_due_at_next_boundary();
    if b.era == Era::Dijkstra {
        // The block is not part of the rule either. The first one after the fork names version 12
        // at least (`HeaderProtVerTooLow`, `Dijkstra/Rules/Bbody.hs`).
        b.header.protocol_version.major = 12;
        return without_the_translation(run(&mut state, &b));
    }
    run(&mut state, &b)
}

/// The state before the translation from Conway to Dijkstra, which is not part of the NEWEPOCH
/// rule: without the parameters that `upgradeDijkstraPParams` adds (`Dijkstra/PParams.hs`). They
/// have to be exactly those of the genesis, so nothing else is taken out of the comparison.
fn without_the_translation(applied: Applied) -> Applied {
    let Applied::Accepted(mut state) = applied else {
        return applied;
    };
    let genesis = DijkstraGenesis::shipped_for_tests();
    let epochs = &mut state.epochs;
    for params in [
        &mut epochs.protocol_params,
        &mut epochs.prev_protocol_params,
    ] {
        let mut upgraded = params.clone();
        genesis.upgrade(&mut upgraded);
        if *params != upgraded {
            return Applied::Harness("the parameters are not those of the Dijkstra genesis".into());
        }
        params.dijkstra = None;
        params.cost_models.plutus_v4 = None;
    }
    Applied::Accepted(state)
}

fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    let msg = p
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into());
    msg.lines().next().unwrap_or("").chars().take(120).collect()
}

fn run(state: &mut LedgerState, b: &Block) -> Applied {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.apply_block(b, BlockValidationMode::ValidateAll)
    }));
    match r {
        Ok(Ok(())) => Applied::Accepted(Box::new(state.clone())),
        // `LedgerError`'s variant name: stable, carries no hashes or amounts.
        Ok(Err(e)) => Applied::Rejected(variant_name(&e)),
        Err(p) => Applied::Harness(format!("apply_block panicked: {}", panic_message(&p))),
    }
}
