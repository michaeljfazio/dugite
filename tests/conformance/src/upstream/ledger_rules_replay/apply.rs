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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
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
use crate::upstream::ledger_rules_replay::replay::sha256_hex;
use crate::upstream::ledger_rules_replay::vector::ImpVector;

/// Tip hash the imported ledger starts at; the harness block's `prev_hash`.
const TIP_HASH: [u8; 32] = [0xA0; 32];
/// `sgNetworkMagic` of the ImpSpec genesis.
const IMP_NETWORK_MAGIC: u64 = 123_456;

/// The forecast horizon of a vector that has one, by the SHA-256 of its signal. The ImpSpec puts it
/// into the `EpochInfo` of the `Globals` (`withForecastHorizon`, cardano-ledger 12.0.1
/// `Dijkstra/ImpTest.hs` L834-858), which are not in the dump. Without it every slot has a time.
///
/// Both are ten slots after the current one, "rejects a Plutus tx whose upper bound is at the
/// forecast horizon" (`UtxoSpec.hs` L802) and the same of a sub-transaction (`SubUtxoSpec.hs` L71).
pub fn forecast_horizon(sig_sha256: &str) -> Option<u64> {
    match sig_sha256 {
        "25a3278b5d244a2a5b135bb30a0ad7010287b13987e8f03ec6d7066111604a12"
        | "0e1e0dd80a213b82a64ff4a2b5c7902268682d12cc179d1c1145c62721c329f1" => Some(5_179_691),
        _ => None,
    }
}

/// `failure` with the text that the ImpSpec's `EpochInfo` gives for a slot past `horizon`, for
/// ours. It is the message of a test, and a node's would be another one.
fn with_the_text_of_the_spec(failure: Vec<u8>, slot: u64, horizon: u64) -> Vec<u8> {
    let text = |text: String| {
        let mut cbor = Vec::new();
        let written = minicbor::Encoder::new(&mut cbor).str(&text).is_ok();
        assert!(written, "a Vec takes every write");
        cbor
    };
    let ours = text(format!(
        "PastHorizon: slot {slot} is at or past the horizon {horizon}"
    ));
    let theirs = text(format!(
        "Slot SlotNo {slot} is at or past the forecast horizon SlotNo {horizon}"
    ));
    match failure.strip_suffix(&ours[..]) {
        Some(before) => [before, &theirs].concat(),
        None => failure,
    }
}

/// Build dugite's ledger state from a decoded ImpSpec state.
///
/// An error is the import's refusal of the state, or of its reward update: it does not
/// follow from the rest of the state as dugite computes it.
pub fn import_state(imp: ImpState) -> Result<(LedgerState, Option<u64>), String> {
    let ImpState {
        kind,
        era,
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
    let hs = to_haskell_ledger_state(nes, era, tip_slot, Hash32::from_bytes(TIP_HASH));
    // As the node does, in the ImpSpec's network.
    let mut state = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet)
        .map_err(|e| format!("import refused: {e}"))?;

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

/// The protocol version that the header of a block in `era` names. In Conway that of the ImpSpec
/// (`withImpInitConformance`). In Dijkstra the highest there is (`MaxVersion`, cardano-ledger-binary
/// 12.0.1 `Version.hs` L63): some vectors enact version 13, and a header may not name less than the
/// chain is at (`HeaderProtVerTooLow`, `Dijkstra/Rules/Bbody.hs`), which these rules do not look at.
fn header_protocol_major(era: Era) -> u64 {
    if era == Era::Dijkstra {
        13
    } else {
        11
    }
}

fn block(era: Era, slot: u64, txs: Vec<dugite_primitives::transaction::Transaction>) -> Block {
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
                major: header_protocol_major(era),
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: txs,
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: (era == Era::Dijkstra).then(Default::default),
    }
}

/// Outcome of applying a signal.
pub enum Applied {
    /// dugite's `apply_block` accepted; the post state.
    Accepted(Box<LedgerState>),
    /// `apply_block` returned an error: the name of the `LedgerError` variant, and its text.
    /// This is dugite refusing the block, which is a verdict.
    Rejected(String, String),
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
    /// What a node of this ledger would answer to a refused transaction: the predicate failures,
    /// each in its CBOR, in the order of the answer. Empty when the validator accepts.
    pub failures: Vec<Vec<u8>>,
    pub applied: Applied,
}

/// The members of a CBOR list, each as its own bytes.
pub fn list_members(cbor: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut d = minicbor::Decoder::new(cbor);
    let members = members(&mut d).map_err(|e| format!("not a list: {e}"))?;
    if d.position() != cbor.len() {
        return Err("bytes after the list".into());
    }
    Ok(members)
}

fn members(d: &mut minicbor::Decoder<'_>) -> Result<Vec<Vec<u8>>, minicbor::decode::Error> {
    let len = d.array()?;
    let mut members = Vec::new();
    loop {
        if len.is_some_and(|len| members.len() as u64 == len) {
            return Ok(members);
        }
        if len.is_none() && d.datatype()? == minicbor::data::Type::Break {
            d.skip()?;
            return Ok(members);
        }
        let start = d.position();
        d.skip()?;
        members.push(d.input()[start..d.position()].to_vec());
    }
}

/// LEDGER's failures in an `ApplyTxErr`, `[[era, [failure, ..]]]`.
///
/// In Conway they are the failures of the reply. Dijkstra's MEMPOOL has its own
/// (`Dijkstra/Rules/Mempool.hs`, `EncCBOR (DijkstraMempoolPredFailure era)`): `[1, failure]` holds
/// one of LEDGER. dugite's encoder uses its `[2, text]` for what it has no form for; that stays as
/// it is, and no failure of LEDGER is equal to it.
fn failures_of_reply(era: Era, reply: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let one = |mut list: Vec<Vec<u8>>, len: usize| {
        (list.len() == len)
            .then(|| list.pop())
            .flatten()
            .ok_or_else(|| "not the reply to a refused transaction".to_string())
    };
    let tagged = one(list_members(reply)?, 1)?;
    let failures = list_members(&one(list_members(&tagged)?, 2)?)?;
    Ok(failures
        .into_iter()
        .map(|failure| match failure.strip_prefix(&[0x82, 0x01]) {
            Some(of_ledger) if era == Era::Dijkstra => of_ledger.to_vec(),
            _ => failure,
        })
        .collect())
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
    // Conway's `Tx era` is `array(4) [body, witnesses, isValid, auxiliary_data]`, Dijkstra's
    // `[body, witnesses, auxiliary_data, isValid]`: with the flag it has only the form of a block
    // (`Dijkstra/Tx.hs`, `EncCBOR (DijkstraTopTxRaw era)`).
    let dijkstra = vec.era == Era::Dijkstra;
    let tx = if dijkstra {
        dugite_serialization::decode::rules::dijkstra_transaction_in_block(&vec.sig_cbor)
    } else {
        dugite_serialization::decode_transaction(6, &vec.sig_cbor)
    };
    let tx = match tx {
        Ok(tx) => tx,
        Err(e) => {
            return LedgerRun {
                validator: None,
                failures: vec![],
                applied: Applied::TxDecodeRejected(e.to_string()),
            }
        }
    };
    let slot = env_slot.unwrap_or(0);
    let horizon = forecast_horizon(&sha256_hex(&vec.sig_cbor));
    state.slot_config.safe_zone_horizon_slot = horizon;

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
        .map_err(|errs| {
            let verdict = ValidatorVerdict {
                classes: errs.iter().map(variant_name).collect(),
                details: errs.iter().map(|e| e.to_string()).collect(),
            };
            // The conversion and the encoder of the node (`LocalTxSubmission`).
            let rejection = dugite_tx_admission::rejection_from_validation_errors(
                errs,
                &tx,
                &state.utxo.utxo_set,
                state.epochs.protocol_params.protocol_version_major,
            );
            let reply = encode_apply_tx_err(&rejection, if dijkstra { 7 } else { 6 });
            (verdict, failures_of_reply(vec.era, &reply))
        })
    }));
    let harness = |why: String| LedgerRun {
        validator: None,
        failures: vec![],
        applied: Applied::Harness(why),
    };
    let (validator, failures) = match validator {
        Ok(Ok(())) => (ValidatorVerdict::default(), vec![]),
        Ok(Err((verdict, Ok(failures)))) => match horizon {
            None => (verdict, failures),
            // Both intervals end at the horizon itself.
            Some(end) => {
                let as_told = |failure| with_the_text_of_the_spec(failure, end, end);
                (verdict, failures.into_iter().map(as_told).collect())
            }
        },
        Ok(Err((_, Err(e)))) => return harness(format!("the encoded rejection: {e}")),
        Err(p) => return harness(format!("validator panicked: {}", panic_message(&p))),
    };

    let applied = run(&mut state, &block(vec.era, slot, vec![tx]));
    LedgerRun {
        validator: Some(validator),
        failures,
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
    // Nor is its header (`header_protocol_major`).
    let before = state.era;
    let era = state.era_due_at_next_boundary();
    let b = block(era, signal_epoch * IMP_EPOCH_LENGTH, vec![]);
    if before != era && era == Era::Dijkstra {
        let vrf_keys = state.certs.vrf_key_hashes.keys().copied().collect();
        return without_the_translation(run(&mut state, &b), &vrf_keys);
    }
    run(&mut state, &b)
}

/// The state before the translation from Conway to Dijkstra, which is not part of the NEWEPOCH
/// rule: without the parameters that `upgradeDijkstraPParams` adds (`Dijkstra/PParams.hs`). They
/// have to be exactly those of the genesis, so nothing else is taken out of the comparison.
///
/// The boundary after the translation is Dijkstra's too, and its SNAP writes the size of the Leios
/// committee and the age of its keys into the new snapshot (`Dijkstra/Rules/Snap.hs` L128), where
/// Conway's writes 0 (`Shelley/Rules/Snap.hs` L86). They are taken back in the same way.
///
/// The translation also counts the VRF keys of the pools anew (`populateVRFKeyHashes`,
/// `Dijkstra/Translation.hs` L118), "since the bookkeeping of the Conway era does not maintain them
/// reliably". Conway's boundary only takes keys out of that map (`Shelley/Rules/PoolReap.hs`
/// L214-216; its HARDFORK counts at version 11 alone, `Conway/Rules/HardFork.hs` L75-76), so a key
/// that was not in it `before` is of the translation. The dump has no state after the translation,
/// so the new count is held against [`vrf_keys_in_use`] of the pools, which are compared.
fn without_the_translation(applied: Applied, before: &HashSet<Hash32>) -> Applied {
    let Applied::Accepted(mut state) = applied else {
        return applied;
    };
    let counted: HashMap<_, _> = (state.certs.vrf_key_hashes.iter())
        .map(|(key, count)| (*key, *count))
        .collect();
    if counted != vrf_keys_in_use(&state) {
        return Applied::Harness("the VRF keys are not counted from the pools".into());
    }
    state
        .certs
        .vrf_key_hashes
        .retain(|key, _| before.contains(key));
    let genesis = DijkstraGenesis::shipped_for_tests();
    let own = state.epochs.protocol_params.dijkstra.as_ref();
    let of_snap = (
        own.map_or(0, |own| own.leios_committee_size),
        state.leios_max_key_age(),
    );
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
    if let Some(mark) = &mut state.epochs.snapshots.mark {
        if (mark.leios_committee_size, mark.leios_max_key_age) != of_snap {
            return Applied::Harness("the snapshot is not that of Dijkstra's SNAP".into());
        }
        (mark.leios_committee_size, mark.leios_max_key_age) = (0, 0);
    }
    Applied::Accepted(state)
}

/// `populateVRFKeyHashes` (cardano-ledger-core 12.0.1 `State/CertState.hs` L546-556): how many pools
/// have each VRF key. Parameters that wait for the next epoch count when they change the key.
fn vrf_keys_in_use(state: &LedgerState) -> HashMap<Hash32, u64> {
    let pools = &state.certs.pool_params;
    let now = pools.values().map(|pool| pool.vrf_keyhash);
    let waiting = (state.certs.future_pool_params.iter())
        .filter(|(id, new)| {
            pools
                .get(*id)
                .is_none_or(|old| old.vrf_keyhash != new.vrf_keyhash)
        })
        .map(|(_, new)| new.vrf_keyhash);
    let mut keys = HashMap::new();
    for key in now.chain(waiting) {
        *keys.entry(key).or_default() += 1;
    }
    keys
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
        Ok(Err(e)) => Applied::Rejected(variant_name(&e), e.to_string()),
        Err(p) => Applied::Harness(format!("apply_block panicked: {}", panic_message(&p))),
    }
}
