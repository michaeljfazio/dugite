//! The forger stamps the era of the ledger TICKED to the forging slot (#1240).
//!
//! Haskell ticks the tip ledger to the forging slot (`getTickedLedgerState`,
//! `applyChainTick`, which performs any hard-fork-combinator era transition due
//! at the epoch boundary) and forges in the ticked era. dugite stamped
//! `ls.era`, the era BEFORE the tick, so on the first block after a due hard
//! fork the block carried the old era tag and the node's own strict era check
//! (`check_block_era`, #1236) rejected it: a block producer could not produce
//! the first block of a hard-fork epoch.
//!
//! These tests drive the REAL forge path, `Node::try_forge_block_at`: leader
//! election, mempool selection, `forge_block`, ChainSelQueue, ledger apply with
//! `ValidateAll`, announce. Nothing is mocked below it. The block that comes
//! out is read back from the ChainDB.

use dugite_ledger::state::FuturePParams;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::{pool_credentials, Harness, EPOCH_LENGTH};

impl Harness {
    /// Make the node a block producer that is allowed to forge: credentials, and
    /// the pool in the `mark` snapshot too (a slot in the NEXT epoch reads
    /// `mark`, the forecast of the next `set`). No peer is added: Haskell's
    /// forging loop reads no peer state, so a producer forges alone.
    pub(super) async fn enable_forging(&mut self) {
        self.node.forging.replace(Some(pool_credentials().0)).await;
        let mut ls = self.node.ledger_state.write().await;
        let set = ls.epochs.snapshots.set.clone().expect("set snapshot");
        ls.epochs.snapshots.mark = Some(set);
    }

    /// Call the real forge at each slot of `[from, to)` until the ledger tip
    /// moves; return the new tip's `(slot, hash)`, or `None` if the forge never
    /// produced an applied block.
    pub(super) async fn forge_first_block_in(
        &mut self,
        from: u64,
        to: u64,
    ) -> Option<(u64, Hash32)> {
        let before = self.ledger_tip_point().await;
        for slot in from..to {
            self.node.try_forge_block_at(SlotNo(slot)).await;
            let now = self.ledger_tip_point().await;
            if now != before {
                return match now {
                    Point::Specific(s, h) => Some((s.0, h)),
                    Point::Origin => None,
                };
            }
        }
        None
    }

    /// The block stored under `hash`, decoded.
    async fn stored_block(&self, hash: &Hash32) -> dugite_primitives::block::Block {
        let cbor = self
            .node
            .chain_db
            .read()
            .await
            .get_block(hash)
            .expect("ChainDB read")
            .expect("forged block is stored");
        self.decode(&cbor).expect("forged block decodes")
    }
}

/// Babbage -> Conway through a PPUP vote for protocol version 9: the ledger is
/// still Babbage when the first block of epoch 1 is forged. The forged block
/// must be the CONWAY block the tick adopts, and the node's own strict
/// acceptance (ledger `ValidateAll` apply) must take it.
#[tokio::test(flavor = "multi_thread")]
async fn forged_first_block_of_a_due_babbage_to_conway_fork_is_conway_and_applies() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    h.enable_forging().await;
    assert_eq!(h.ledger_era().await, Era::Babbage, "ledger is pre-tick");

    let (slot, hash) = h
        .forge_first_block_in(EPOCH_LENGTH, EPOCH_LENGTH + 100)
        .await
        .expect("the forge must produce a block the node's own acceptance takes");

    assert!(slot >= EPOCH_LENGTH, "first block of epoch 1");
    let block = h.stored_block(&hash).await;
    assert_eq!(block.era, Era::Conway, "stamped with the TICKED era");
    assert_eq!(*block.prev_hash(), parent.1);
    assert_eq!(
        h.ledger_era().await,
        Era::Conway,
        "applied: ledger is Conway"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    // The header protocol version is the node software's, not the ledger's
    // (Haskell `shelleyProtocolVersion $ configBlock`, constant per node).
    assert_eq!(
        block.header.protocol_version,
        h.node.config.node_protocol_version()
    );
}

/// The first block of a chain is in the chain's start era, which the configuration gives,
/// and a first block with any other tag is refused.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_block_of_a_chain_has_its_start_era() {
    for (major, era) in [(8, Era::Babbage), (10, Era::Conway)] {
        let mut h = Harness::new(major).await;
        assert_eq!(h.ledger_tip_point().await, Point::Origin);
        assert_eq!(h.ledger_era().await, era);
        let other = if era == Era::Babbage { 7 } else { 6 };
        let (_, cbor) = h
            .honest_leader_block(era, major, 1, 200, 1, Hash32::ZERO)
            .await;
        // Conway's and Babbage's tag on the wire is their era index + 1.
        let mut wrong = cbor.clone();
        assert_eq!(wrong[..2], [0x82, 13 - other], "control: the tag of {era}");
        wrong[1] = other;
        h.deliver(&wrong).await;
        assert_eq!(h.ledger_tip_point().await, Point::Origin, "refused");

        h.enable_forging().await;
        let (_, hash) = h
            .forge_first_block_in(1, 200)
            .await
            .expect("the first block of the chain");
        assert_eq!(h.stored_block(&hash).await.era, era);
        assert_eq!(h.ledger_era().await, era);
    }
}

/// dugite makes Praos headers only: on a chain that starts in Alonzo it does not forge, and
/// says so once.
#[tokio::test(flavor = "multi_thread")]
async fn a_producer_does_not_forge_in_an_era_before_babbage() {
    let mut h = Harness::new(6).await;
    assert_eq!(h.ledger_era().await, Era::Alonzo);
    h.enable_forging().await;
    let (log, _guard) = super::header_shadow_tests::Log::start();
    assert_eq!(h.forge_first_block_in(1, 100).await, None);
    assert_eq!(h.ledger_tip_point().await, Point::Origin);
    let log = log.take();
    assert_eq!(log.matches("Not forging").count(), 1, "{log}");
    assert!(log.contains("the chain is in Alonzo"), "{log}");
    assert_eq!(log.matches("TraceStartLeadershipCheck").count(), 0, "{log}");
}

/// The same fork enacted by a `TestConwayHardForkAtEpoch` trigger (how a
/// devnet is driven across a fork with no vote): no protocol-version change.
#[tokio::test(flavor = "multi_thread")]
async fn forged_first_block_of_a_trigger_fork_is_conway_and_applies() {
    let mut h = Harness::new(8).await;
    let _parent = h.bootstrap(Era::Babbage, 8).await;
    h.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    h.enable_forging().await;

    let (_, hash) = h
        .forge_first_block_in(EPOCH_LENGTH, EPOCH_LENGTH + 100)
        .await
        .expect("the forge must produce an applied block");
    assert_eq!(h.stored_block(&hash).await.era, Era::Conway);
    assert_eq!(h.ledger_era().await, Era::Conway);
}

/// PV9 -> PV10 inside Conway: the era tag does not change, so the era rule has
/// nothing to reject, but the same forge path must still produce a block the
/// node accepts across an ENACTED `HardForkInitiation`.
///
/// The enactment is real: the frozen pulser the first epoch boundary installed
/// is given a ratified `HardForkInitiation` to PV10 (the proposal in its frozen
/// set, its id in `rsEnacted`) and `futurePParams` is definite at PV10, which
/// is what Haskell's `predictFuturePParams` holds from that boundary on. The
/// boundary into epoch 2 then enacts it through the ledger's own EPOCH rule.
#[tokio::test(flavor = "multi_thread")]
async fn forged_first_block_of_a_pv9_to_pv10_conway_fork_applies() {
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::transaction::GovAction;

    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    h.enable_forging().await;

    // Epoch 1: one block, so the epoch 0 -> 1 boundary installs a real pulser.
    let (slot1, hash1) = h
        .forge_first_block_in(EPOCH_LENGTH, EPOCH_LENGTH + 100)
        .await
        .expect("an epoch 1 block applies");
    assert!(slot1 < 2 * EPOCH_LENGTH, "block is in epoch 1");
    assert_ne!(hash1, parent.1);

    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.epoch, EpochNo(1));
    }
    enact_at_the_next_boundary(
        &h,
        GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (10, 0),
        },
        |next| {
            next.protocol_version_major = 10;
            next.protocol_version_minor = 0;
        },
    )
    .await;
    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.epochs.protocol_params.protocol_version_major, 9);
        assert_eq!(ls.next_epoch_protocol_major(), 10);
        assert_eq!(ls.era_due_at_next_boundary(), Era::Conway);
    }

    let (slot2, hash2) = h
        .forge_first_block_in(2 * EPOCH_LENGTH, 2 * EPOCH_LENGTH + 100)
        .await
        .expect("the first block of the PV10 epoch applies");
    assert!(slot2 >= 2 * EPOCH_LENGTH);
    assert_eq!(h.stored_block(&hash2).await.era, Era::Conway);
    let ls = h.node.ledger_state.read().await;
    assert_eq!(ls.era, Era::Conway);
    assert_eq!(
        ls.epochs.protocol_params.protocol_version_major, 10,
        "the boundary enacted the HardForkInitiation"
    );
}

/// Make the next boundary enact `action`, whose effect on the parameters is `change`: the pulser
/// the last boundary froze gets it as its ratified and enacted plan, and `futurePParams` holds
/// the parameters that follow (`predictFuturePParams`). The boundary itself applies the plan;
/// `futurePParams` alone changes what the tick forecasts and nothing in the ledger. The ledger
/// must have crossed a boundary already, or there is no pulser. The pool also gets its stake back
/// in `mark`, which that boundary rotated and the next epoch's leaders are elected from.
pub(super) async fn enact_at_the_next_boundary(
    h: &Harness,
    action: dugite_primitives::transaction::GovAction,
    change: impl FnOnce(&mut dugite_primitives::protocol_params::ProtocolParameters),
) {
    use dugite_ledger::state::ProposalState;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::transaction::{GovActionId, ProposalProcedure};
    let gid = GovActionId {
        transaction_id: Hash32::from_bytes([0xaa; 32]),
        action_index: 0,
    };
    let mut ls = h.node.ledger_state.write().await;
    let set = ls.epochs.snapshots.set.clone().expect("set snapshot");
    ls.epochs.snapshots.mark = Some(set);
    let epoch = ls.epoch;
    let mut next = ls.epochs.protocol_params.clone();
    change(&mut next);
    let gov = std::sync::Arc::make_mut(&mut ls.gov.governance);
    gov.future_pparams = FuturePParams::DefinitePParamsUpdate(Box::new(next.clone()));
    let pulser = gov
        .drep_pulsing_state
        .as_mut()
        .expect("the last boundary froze a pulser");
    pulser.snapshot.proposals.insert(
        gid.clone(),
        ProposalState {
            procedure: ProposalProcedure {
                deposit: dugite_primitives::value::Lovelace(0),
                return_addr: vec![0xe0; 29],
                gov_action: action,
                anchor: dugite_primitives::transaction::Anchor {
                    url: "https://example.invalid/action.json".to_string(),
                    data_hash: Hash32::from_bytes([0xbb; 32]),
                },
            },
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(10),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        },
    );
    pulser.ratify_state.computed_at_epoch = epoch;
    pulser.ratify_state.enacted = vec![gid];
    pulser.ratify_state.has_pparams_changes = true;
    pulser.ratify_state.cur_pparams = next;
}

/// A producer with a block in epoch 1 and a pool holding one signed spend (fee 400_000, valid
/// under the tip's parameters), whose next boundary raises `min_fee_b` to 5_000_000: valid now,
/// refused by the ledger the next boundary produces. Returns the tip's slot and the tx.
async fn pool_with_a_tx_the_next_boundary_refuses(h: &mut Harness) -> (u64, Hash32) {
    use super::startup_replay_tests::{output_to, signed_spend, spender};
    use dugite_primitives::transaction::{GovAction, ProtocolParamUpdate, TransactionInput};
    let _parent = h.bootstrap(Era::Conway, 10).await;
    h.enable_forging().await;
    let (tip, _) = h
        .forge_first_block_in(EPOCH_LENGTH, EPOCH_LENGTH + 50)
        .await
        .expect("an epoch 1 block applies");
    let sk = spender();
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x4b; 32]),
        index: 0,
    };
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(input.clone(), output_to(&sk, 10_000_000));
    enact_at_the_next_boundary(
        h,
        GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate {
                min_fee_b: Some(5_000_000),
                ..Default::default()
            }),
            policy_hash: None,
        },
        |next| next.min_fee_b = 5_000_000,
    )
    .await;
    let tx = signed_spend(&sk, input, 10_000_000);
    let hash = tx.hash;
    h.node.mempool.add_tx(hash, tx, 200).expect("pooled");
    (tip, hash)
}

/// The boundary enacts a minimum fee the pooled tx does not pay: the first block after it does
/// not hold the tx, applies, and its sync with the new parameters evicts the tx.
#[tokio::test(flavor = "multi_thread")]
async fn forged_first_block_after_a_boundary_leaves_out_a_tx_the_new_parameters_refuse() {
    let mut h = Harness::new(10).await;
    let (_, hash) = pool_with_a_tx_the_next_boundary_refuses(&mut h).await;

    let (_, block_hash) = h
        .forge_first_block_in(2 * EPOCH_LENGTH, 2 * EPOCH_LENGTH + 100)
        .await
        .expect("a block without the refused tx applies");
    assert!(
        h.stored_block(&block_hash).await.transactions.is_empty(),
        "the tx the new minimum fee refuses is not in the block"
    );
    let min_fee_b = h
        .node
        .ledger_state
        .read()
        .await
        .epochs
        .protocol_params
        .min_fee_b;
    assert_eq!(min_fee_b, 5_000_000, "the boundary enacted the change");
    assert!(
        !h.node.mempool.contains(&hash),
        "the sync judges the pool under the new parameters"
    );
}

/// Control: the same pool and the same tx, forged INSIDE the ledger's epoch (no tick), where the
/// tip's parameters apply: the tx is in the block.
#[tokio::test(flavor = "multi_thread")]
async fn forged_block_inside_the_epoch_keeps_a_tx_the_next_boundary_would_refuse() {
    let mut h = Harness::new(10).await;
    let (tip, hash) = pool_with_a_tx_the_next_boundary_refuses(&mut h).await;
    let (_, block_hash) = h
        .forge_first_block_in(tip + 1, 2 * EPOCH_LENGTH - 1)
        .await
        .expect("a block inside epoch 1 applies");
    let txs = h.stored_block(&block_hash).await.transactions;
    assert_eq!(txs.iter().map(|t| t.hash).collect::<Vec<_>>(), vec![hash]);
}

/// A signed Conway spend of `input` (worth `coin`, fee 400_000) to `sk`, with `ttl`.
pub(super) fn signed_spend_with_ttl(
    sk: &dugite_crypto::keys::PaymentSigningKey,
    input: dugite_primitives::transaction::TransactionInput,
    coin: u64,
    ttl: Option<SlotNo>,
) -> dugite_primitives::transaction::Transaction {
    use dugite_primitives::transaction::{Transaction, VKeyWitness};
    const FEE: u64 = 400_000;
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![super::startup_replay_tests::output_to(sk, coin - FEE)];
    tx.body.fee = dugite_primitives::value::Lovelace(FEE);
    tx.body.ttl = ttl;
    let raw = dugite_serialization::encode_transaction_body(&tx.body);
    tx.hash = dugite_primitives::hash::blake2b_256(&raw);
    tx.raw_body_cbor = Some(raw);
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    });
    tx
}

/// A dependent chain whose parent's TTL has expired at the forging slot: the forger leaves out
/// the parent AND the child that spends its output (the pool's virtual UTxO still lists that
/// output), and keeps an independent tx. Haskell's `computeSnapshot` reapplies the pool in
/// order against the ticked state, so the child finds no input. Selecting the child forges a
/// block the node's own apply rejects (`BadInputsUTxO`); that evicts every tx of it, the
/// independent one included, so the block that finally applies is empty.
#[tokio::test(flavor = "multi_thread")]
async fn forged_block_leaves_out_the_child_of_a_parent_whose_ttl_expired() {
    use super::startup_replay_tests::{output_to, signed_spend, spender};
    use dugite_primitives::transaction::TransactionInput;
    let mut h = Harness::new(10).await;
    let parent_point = h.bootstrap(Era::Conway, 10).await;
    h.enable_forging().await;
    let sk = spender();
    let (a, b) = (
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x5a; 32]),
            index: 0,
        },
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x5b; 32]),
            index: 0,
        },
    );
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(a.clone(), output_to(&sk, 10_000_000));
        ls.utxo
            .utxo_set
            .insert(b.clone(), output_to(&sk, 10_000_000));
    }
    let first_forge_slot = parent_point.0 + 1;
    // Valid until (excluding) the first slot the forger tries: expired at every forging slot.
    let parent = signed_spend_with_ttl(&sk, a, 10_000_000, Some(SlotNo(first_forge_slot)));
    let child = signed_spend(
        &sk,
        TransactionInput {
            transaction_id: parent.hash,
            index: 0,
        },
        9_600_000,
    );
    let other = signed_spend(&sk, b, 10_000_000);
    let (parent_h, child_h, other_h) = (parent.hash, child.hash, other.hash);
    for tx in [parent, child, other] {
        h.node.mempool.add_tx(tx.hash, tx, 200).expect("pooled");
    }

    let (_, block_hash) = h
        .forge_first_block_in(first_forge_slot, EPOCH_LENGTH - 1)
        .await
        .expect("a block without the expired chain applies");
    let txs = h.stored_block(&block_hash).await.transactions;
    assert_eq!(
        txs.iter().map(|t| t.hash).collect::<Vec<_>>(),
        vec![other_h],
        "neither the expired parent {parent_h:?} nor its child {child_h:?} is in the block"
    );
}

/// [`signed_mint`] under the policy `\_ _ -> error`, whose evaluation always fails.
pub(super) fn signed_failing_mint(
    sk: &dugite_crypto::keys::PaymentSigningKey,
    fund: dugite_primitives::transaction::TransactionInput,
    collateral: dugite_primitives::transaction::TransactionInput,
    cost_models: &dugite_primitives::transaction::CostModels,
) -> dugite_primitives::transaction::Transaction {
    let error = dugite_uplc::term::Term::Error;
    signed_mint(sk, fund, collateral, cost_models, error, None)
}

/// A signed Conway tx (real body hash) spending `fund` (10 ADA, fee 2 ADA) to `sk`, posting
/// `collateral`, and minting one token under the PlutusV1 policy `\_ _ -> body`, valid before slot
/// `ttl`. Its script-integrity hash is over `cost_models`.
pub(super) fn signed_mint(
    sk: &dugite_crypto::keys::PaymentSigningKey,
    fund: dugite_primitives::transaction::TransactionInput,
    collateral: dugite_primitives::transaction::TransactionInput,
    cost_models: &dugite_primitives::transaction::CostModels,
    body: dugite_uplc::term::Term,
    ttl: Option<SlotNo>,
) -> dugite_primitives::transaction::Transaction {
    use dugite_primitives::transaction::{
        ExUnits, PlutusData, Redeemer, RedeemerTag, Transaction, VKeyWitness,
    };
    use dugite_primitives::value::AssetName;
    use dugite_uplc::term::Term;
    use std::rc::Rc;
    const FEE: u64 = 2_000_000;
    let script = dugite_uplc::Program {
        version: dugite_uplc::Program::version_triple(1, 0, 0),
        term: Term::Lam(Rc::new(Term::Lam(Rc::new(body)))),
    }
    .to_cbor()
    .expect("encode script");
    let policy = dugite_primitives::hash::blake2b_224_tagged(1, &script);
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![fund];
    tx.body.ttl = ttl;
    let mut out = super::startup_replay_tests::output_to(sk, 10_000_000 - FEE);
    out.value
        .multi_asset
        .entry(policy)
        .or_default()
        .insert(AssetName(b"T".to_vec()), 1);
    tx.body.outputs = vec![out];
    tx.body.fee = dugite_primitives::value::Lovelace(FEE);
    tx.body
        .mint
        .entry(policy)
        .or_default()
        .insert(AssetName(b"T".to_vec()), 1);
    tx.body.collateral = vec![collateral];
    tx.witness_set.plutus_v1_scripts = vec![script];
    tx.witness_set.redeemers = vec![Redeemer {
        tag: RedeemerTag::Mint,
        index: 0,
        data: PlutusData::Integer(0.into()),
        ex_units: ExUnits {
            mem: 1_000_000,
            steps: 500_000_000,
        },
    }];
    tx.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
        &tx.witness_set.redeemers,
        &[],
        cost_models,
        true,
        false,
        false,
        None,
        None,
        true,
    ));
    let raw = dugite_serialization::encode_transaction_body(&tx.body);
    tx.hash = dugite_primitives::hash::blake2b_256(&raw);
    tx.raw_body_cbor = Some(raw);
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    });
    tx
}

/// A pool admitted under PV9 for a ledger that has not moved yet: a tx whose minting policy
/// fails, with its Phase-2 verdict recorded, and a payment. Returns the payment's hash.
async fn pool_a_failing_script_and_a_payment(h: &Harness) -> Hash32 {
    use super::startup_replay_tests::{output_to, signed_spend, spender};
    use dugite_primitives::transaction::{CostModels, TransactionInput};
    let sk = spender();
    let input = |tag: u8| TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    };
    let cost_models = CostModels {
        plutus_v1: Some(vec![100; 166]),
        ..Default::default()
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        for tag in [0x6a, 0x6b, 0x6c] {
            ls.utxo
                .utxo_set
                .insert(input(tag), output_to(&sk, 10_000_000));
        }
        ls.epochs.protocol_params.cost_models = cost_models.clone();
        // The pool's verdicts stand on the tip's basis (PV9, these cost models).
        *h.node.mempool_phase2_basis.lock().unwrap() = Some(
            dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params),
        );
    }
    let failing = signed_failing_mint(&sk, input(0x6a), input(0x6b), &cost_models);
    let payment = signed_spend(&sk, input(0x6c), 10_000_000);
    let hash = payment.hash;
    for tx in [failing, payment] {
        h.node.mempool.add_tx(tx.hash, tx, 600).expect("pooled");
    }
    hash
}

/// The transactions of the first block the node forges and adopts in `[from, to)`, and its slot.
async fn forged_txs(h: &mut Harness, from: u64, to: u64) -> (u64, Vec<Hash32>) {
    let (slot, hash) = h
        .forge_first_block_in(from, to)
        .await
        .expect("a forged block applies");
    let block = h.stored_block(&hash).await;
    (slot, block.transactions.iter().map(|t| t.hash).collect())
}

/// The forger hands the snapshot the basis the pool's Phase-2 verdicts were RECORDED under
/// (`mempool_phase2_basis`), not the ledger's. With the ledger at PV10 and the verdicts of PV9,
/// the block must re-run Phase-2 and leave the failing script out. Passing the ledger's basis as
/// the recorded one skips Phase-2, selects the tx, and forges a block the node's own
/// `ValidateAll` apply rejects; that evicts every tx of it, so the block that finally applies is
/// empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_reruns_phase2_when_the_pools_verdicts_are_of_another_version() {
    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    h.enable_forging().await;
    let payment = pool_a_failing_script_and_a_payment(&h).await;
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.protocol_params.protocol_version_major = 10;
    }
    let (_, txs) = forged_txs(&mut h, parent.0 + 1, EPOCH_LENGTH - 1).await;
    assert_eq!(txs, vec![payment], "the failing script is not in the block");
}

/// The boundary enacts protocol version 10. The first block after it takes no pooled tx, its sync
/// re-runs Phase-2 and evicts the tx whose script fails, and the next block takes the payment.
#[tokio::test(flavor = "multi_thread")]
async fn the_blocks_after_a_pv_change_leave_out_a_failing_script() {
    use dugite_primitives::transaction::GovAction;
    let mut h = Harness::new(9).await;
    let _parent = h.bootstrap(Era::Conway, 9).await;
    h.enable_forging().await;
    // A block in epoch 1: the boundary into it freezes the pulser the next boundary applies.
    h.forge_first_block_in(EPOCH_LENGTH, EPOCH_LENGTH + 100)
        .await
        .expect("an epoch 1 block applies");
    let payment = pool_a_failing_script_and_a_payment(&h).await;
    enact_at_the_next_boundary(
        &h,
        GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (10, 0),
        },
        |next| {
            next.protocol_version_major = 10;
            next.protocol_version_minor = 0;
        },
    )
    .await;
    let (first, txs) = forged_txs(&mut h, 2 * EPOCH_LENGTH, 2 * EPOCH_LENGTH + 100).await;
    assert_eq!(txs, vec![], "the first block of the epoch");
    {
        let ls = h.node.ledger_state.read().await;
        let pv = ls.epochs.protocol_params.protocol_version_major;
        assert_eq!(
            pv, 10,
            "the boundary moved the ledger, not only the forecast"
        );
    }
    assert_eq!(
        h.node.mempool.tx_hashes_ordered(),
        vec![payment],
        "the first block's sync evicted the failing script and nothing else"
    );
    let (_, txs) = forged_txs(&mut h, first + 1, 3 * EPOCH_LENGTH - 1).await;
    assert_eq!(txs, vec![payment], "the failing script is not in the block");
}

/// A slot inside the ledger's own epoch needs no tick: the era is the ledger's,
/// even when a fork is due at the NEXT boundary.
#[tokio::test(flavor = "multi_thread")]
async fn forged_block_inside_the_current_epoch_keeps_the_ledger_era_before_a_due_fork() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    h.enable_forging().await;
    let from = parent.0 + 1;
    assert!(from + 20 < EPOCH_LENGTH, "stay inside epoch 0");
    let (_, hash) = h
        .forge_first_block_in(from, EPOCH_LENGTH - 1)
        .await
        .expect("a block inside epoch 0 applies");
    assert_eq!(h.stored_block(&hash).await.era, Era::Babbage);
    assert_eq!(h.ledger_era().await, Era::Babbage);
}

/// No fork due: the first block of the next epoch keeps the ledger's era.
#[tokio::test(flavor = "multi_thread")]
async fn forged_first_block_of_an_epoch_with_no_fork_due_keeps_the_era() {
    let mut h = Harness::new(10).await;
    let _parent = h.bootstrap(Era::Conway, 10).await;
    h.enable_forging().await;
    let (_, hash) = h
        .forge_first_block_in(EPOCH_LENGTH, EPOCH_LENGTH + 100)
        .await
        .expect("applies");
    assert_eq!(h.stored_block(&hash).await.era, Era::Conway);
}

/// The forger's era and the acceptance rule agree for every due-fork shape the
/// ledger can express, evaluated for the forging slot.
#[tokio::test(flavor = "multi_thread")]
async fn forger_era_equals_the_era_the_acceptance_rule_requires() {
    let mut h = Harness::new(8).await;
    // Ledger at Origin: the placeholder era is kept.
    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.era_at_slot_after_tick(EPOCH_LENGTH + 5), ls.era);
    }
    let _parent = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    let ls = h.node.ledger_state.read().await;
    assert_eq!(ls.era_at_slot_after_tick(EPOCH_LENGTH + 5), Era::Conway);
    assert_eq!(
        ls.era_at_slot_after_tick(EPOCH_LENGTH + 5),
        ls.era_due_at_next_boundary()
    );
    assert_eq!(ls.era_at_slot_after_tick(EPOCH_LENGTH - 1), Era::Babbage);
}

/// The eviction decision of the forge's self-apply failure path: a wrong era tag
/// is not the transactions' fault, so they stay in the mempool.
#[test]
fn a_wrong_era_failure_does_not_blame_the_mempool_transactions() {
    use dugite_ledger::state::LedgerError;
    let wrong_era = LedgerError::WrongBlockEra {
        block_era: Era::Babbage,
        ledger_era: Era::Babbage,
        reason: "era is not the era the epoch tick adopts",
    };
    assert!(!super::own_block_failure_blames_transactions(&wrong_era));
    let other = LedgerError::InvalidTransaction("bad tx".into());
    assert!(super::own_block_failure_blames_transactions(&other));
}

/// Conway's block rule on mainnet: a header names at most one version above the chain's. A
/// block that names more is refused as a whole and remembered as invalid, on a testnet it is
/// taken.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_names_two_versions_above_mainnets_is_invalid() {
    use dugite_primitives::network::NetworkId;
    for (network, major, taken) in [
        (NetworkId::Mainnet, 12, false),
        (NetworkId::Mainnet, 11, true),
        (NetworkId::Testnet, 12, true),
    ] {
        let mut h = Harness::new(10).await;
        let (parent_slot, parent) = h.bootstrap(Era::Conway, 10).await;
        h.node.consensus.set_strict_verification(true);
        h.node.ledger_state.write().await.set_node_network(network);
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, major, parent_slot + 1, 300, 2, parent)
            .await;
        let failures = h.header_failures();
        let hash = *h.deliver(&cbor).await.hash();
        let what = format!("{network:?}, header {major}");
        let tip = if taken {
            Point::Specific(SlotNo(slot), hash)
        } else {
            Point::Specific(SlotNo(parent_slot), parent)
        };
        assert_eq!(h.ledger_tip_point().await, tip, "{what}");
        assert_eq!(h.chain_db_tip_point().await, tip, "{what}");
        assert_eq!(h.is_marked_invalid(&hash).await, !taken, "{what}");
        // The block's fault, not the header's.
        assert_eq!(h.header_failures(), failures, "{what}");
    }
}

/// This node names version 11. While mainnet is at 9 it does not sign a block that everyone
/// would refuse; at 10, and on a testnet, it forges.
#[tokio::test(flavor = "multi_thread")]
async fn the_forger_makes_no_block_that_names_too_high_a_version() {
    use dugite_primitives::network::NetworkId;
    use std::sync::atomic::Ordering;
    for (network, chain, forges) in [
        (NetworkId::Mainnet, 9, false),
        (NetworkId::Mainnet, 10, true),
        (NetworkId::Testnet, 9, true),
    ] {
        let what = format!("{network:?}, chain at {chain}");
        let mut h = Harness::new(chain).await;
        assert_eq!(h.node.config.node_protocol_version().major, 11, "control");
        let (parent_slot, _) = h.bootstrap(Era::Conway, chain).await;
        h.node.ledger_state.write().await.set_node_network(network);
        h.enable_forging().await;
        let (log, _guard) = super::header_shadow_tests::Log::start();
        let forged = h
            .forge_first_block_in(parent_slot + 1, parent_slot + 60)
            .await;
        assert_eq!(forged.is_some(), forges, "{what}");
        let log = log.take();
        assert_eq!(log.contains("Not forging: the protocol version"), !forges);
        assert_eq!(log.contains("TraceForgedBlock"), forges, "{what}: {log}");
        let failures = h.node.metrics.forge_failures.load(Ordering::Relaxed);
        assert_eq!(failures > 0, !forges, "{what}");
    }
}
