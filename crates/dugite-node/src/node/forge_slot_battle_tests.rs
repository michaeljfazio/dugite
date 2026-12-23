//! A slot battle is forged on the state of the competing block's PARENT.
//!
//! A peer's block already fills our slot, so our block gets the same predecessor (Haskell's
//! `mkCurrentBlockContext`, ouroboros-consensus 5.5.0.0 `NodeKernel/Forge.hs` L201-261). Haskell
//! then takes everything from a forker at that predecessor (L81-115). dugite built on the
//! predecessor too, but read nonce, stake, limits, accounts and UTxO from the live ledger, which
//! has the competing block applied.
//!
//! These tests drive the real path on the LSM store: a peer's block through `apply_fetched_block`,
//! then `Node::try_forge_block_at` for the same slot. Both blocks are the harness pool's; ours
//! carries the higher opcert number, so chain selection prefers it, and the node switches to it by
//! a rollback of one block and a `ValidateAll` apply. "Adopted" therefore means valid.

use std::sync::atomic::Ordering;

use dugite_ledger::ledger_seq::LedgerSeq;
use dugite_ledger::state::ledger_view::{LedgerView, ParentState};
use dugite_ledger::utxo::UtxoLookup;
use dugite_ledger::LedgerState;
use dugite_primitives::block::Block;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    Certificate, CostModels, NativeScript, OutputDatum, PlutusData, ScriptRef, Transaction,
    TransactionBody, TransactionInput, TransactionOutput, VKeyWitness,
};
use dugite_primitives::value::Lovelace;
use dugite_uplc::term::{Constant, Term};

use super::era_tag_tests::{
    pool_credentials, pool_credentials_with_counter, Harness, EPOCH_LENGTH,
};
use super::forge_check::ForgeFacts;
use super::forge_era_tests::signed_mint;
use super::startup_replay_tests::{extend, lsm_storage, output_to, spender};

const PV: u64 = 10;
const COIN: u64 = 10_000_000;
const FEE: u64 = 400_000;
const KEY_DEPOSIT: u64 = 2_000_000;

fn outpoint(id: Hash32, index: u32) -> TransactionInput {
    TransactionInput {
        transaction_id: id,
        index,
    }
}

/// The output the harness ledger holds under `tag`.
fn funded(tag: u8) -> TransactionInput {
    outpoint(Hash32::from_bytes([tag; 32]), 0)
}

/// A signed spend of `input` (worth `coin`), its body passed through `edit`.
fn spend(
    input: TransactionInput,
    coin: u64,
    edit: impl FnOnce(&mut TransactionBody),
) -> Transaction {
    let sk = spender();
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![output_to(&sk, coin - FEE)];
    tx.body.fee = Lovelace(FEE);
    edit(&mut tx.body);
    let raw = dugite_serialization::encode_transaction_body(&tx.body);
    tx.hash = blake2b_256(&raw);
    tx.raw_body_cbor = Some(raw);
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    });
    tx
}

/// `tx`'s first output.
fn first_output(tx: &Transaction) -> TransactionInput {
    outpoint(tx.hash, 0)
}

fn hashes(txs: &[Transaction]) -> Vec<Hash32> {
    txs.iter().map(|tx| tx.hash).collect()
}

fn cost_models() -> CostModels {
    CostModels {
        plutus_v1: Some(vec![100; 166]),
        ..Default::default()
    }
}

/// A node one block after genesis, with the outputs `funded(1..=9)` of `COIN` each.
struct Battle {
    h: Harness,
    parent: (u64, Hash32),
}

impl Battle {
    /// `opcert`: our forger's counter. The peer's block carries 0; the higher one is preferred,
    /// and with equal ones the block that was there first stays.
    async fn new(opcert: u64) -> Self {
        let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
        let parent = h.bootstrap(Era::Conway, PV).await;
        h.enable_forging().await;
        h.node
            .forging
            .replace(Some(pool_credentials_with_counter(opcert).0))
            .await;
        {
            let mut ls = h.node.ledger_state.write().await;
            assert!(ls.utxo.utxo_set.has_store(), "the default backend");
            ls.epochs.protocol_params.cost_models = cost_models();
            for tag in 1..=9 {
                let output = output_to(&spender(), COIN);
                ls.utxo.utxo_set.insert(funded(tag), output);
            }
        }
        // What was written into the live state above is in the rebuilt one as well.
        h.node.reanchor_ledger_seq("test setup").await;
        Battle { h, parent }
    }

    /// The first slot from `from` on that the pool leads on top of the parent.
    async fn slot_from(&mut self, from: u64) -> u64 {
        self.h
            .honest_leader_block(Era::Conway, PV, from, from + 90, 2, self.parent.1)
            .await
            .0
    }

    /// Apply a peer's block with `txs` at `slot`, on top of the parent.
    async fn compete_at(&mut self, slot: u64, txs: Vec<Transaction>) -> Block {
        let cbor = self
            .h
            .forge_at_with_txs(Era::Conway, PV, slot, 2, self.parent.1, txs)
            .await;
        let block = self.h.deliver(&cbor).await;
        assert_eq!(
            self.tip().await,
            *block.hash(),
            "the competing block is the tip"
        );
        block
    }

    /// [`Self::compete_at`] in the parent's epoch.
    async fn compete(&mut self, txs: Vec<Transaction>) -> Block {
        let slot = self.slot_from(self.parent.0 + 1).await;
        assert!(slot < EPOCH_LENGTH, "the epoch of the parent");
        self.compete_at(slot, txs).await
    }

    fn pool(&self, txs: &[Transaction]) {
        for tx in txs {
            let added = self.h.node.mempool.add_tx(tx.hash, tx.clone(), 300);
            added.expect("pooled");
        }
    }

    async fn tip(&self) -> Hash32 {
        *self.h.ledger_tip_point().await.hash().expect("a block")
    }

    /// Forge at the competing block's slot and return our block, which must be adopted.
    async fn win(&mut self, competing: &Block) -> Block {
        self.h.node.try_forge_block_at(competing.slot()).await;
        let tip = self.tip().await;
        assert_ne!(tip, *competing.hash(), "our block was not adopted");
        assert_eq!(
            self.h.chain_db_tip_point().await,
            self.h.ledger_tip_point().await
        );
        let stored = self.h.node.chain_db.read().await.get_block(&tip);
        let ours = self
            .h
            .decode(&stored.expect("ChainDB read").expect("stored"))
            .expect("decodes");
        assert_eq!(ours.slot(), competing.slot());
        assert_eq!(ours.block_number(), competing.block_number());
        assert_eq!(ours.prev_hash(), competing.prev_hash());
        let battles = &self.h.node.metrics.forge_slot_battles_total;
        assert_eq!(battles.load(Ordering::Relaxed), 1);
        assert_eq!(self.h.node.metrics.blocks_forged.load(Ordering::Relaxed), 1);
        ours
    }
}

/// A pooled child of a transaction in the competing block must not be in ours: its input does not
/// exist on the parent. It was selected, `ValidateAll` refused the block, the slot was lost, and
/// the eviction that followed took the unrelated transaction along.
#[tokio::test(flavor = "multi_thread")]
async fn a_pooled_child_of_a_competing_tx_stays_out_of_our_block() {
    let mut b = Battle::new(1).await;
    let included = spend(funded(1), COIN, |_| {});
    let competing = b.compete(vec![included.clone()]).await;
    let child = spend(first_output(&included), COIN - FEE, |_| {});
    let unrelated = spend(funded(2), COIN, |_| {});
    b.pool(&[child, unrelated.clone()]);

    let ours = b.win(&competing).await;

    assert_eq!(hashes(&ours.transactions), [unrelated.hash]);
}

/// A transaction that is in the competing block and valid on the parent goes into ours.
///
/// The transaction is put in the pool by hand: a running node cannot get here today. The sync
/// that removes the competing block's transactions from the pool runs in the same step as its
/// adoption, before the forge. (Haskell's forger too only sees what is still pooled:
/// `implGetSnapshotFor`, `Mempool/Query.hs` L29-50.) It can happen once the pool may lag.
#[tokio::test(flavor = "multi_thread")]
async fn a_still_pooled_tx_of_the_competing_block_is_in_ours() {
    let mut b = Battle::new(1).await;
    let included = spend(funded(1), COIN, |_| {});
    let competing = b.compete(vec![included.clone()]).await;
    let child = spend(first_output(&included), COIN - FEE, |_| {});
    b.pool(&[included.clone(), child.clone()]);

    let ours = b.win(&competing).await;

    assert_eq!(hashes(&ours.transactions), [included.hash, child.hash]);
}

/// The accounts are the parent's as well: the competing block registers the stake key that a
/// pooled transaction registers with other money. Refused after that block, valid before it.
#[tokio::test(flavor = "multi_thread")]
async fn accounts_are_read_before_the_competing_block() {
    let mut b = Battle::new(1).await;
    let register = |tag| {
        spend(funded(tag), COIN - KEY_DEPOSIT, |body| {
            body.certificates = vec![Certificate::ConwayStakeRegistration {
                credential: Credential::VerificationKey(spender().verification_key().hash()),
                deposit: Lovelace(KEY_DEPOSIT),
            }];
        })
    };
    let competing = b.compete(vec![register(1)]).await;
    let pooled = register(2);
    b.pool(std::slice::from_ref(&pooled));

    let ours = b.win(&competing).await;

    assert_eq!(hashes(&ours.transactions), [pooled.hash]);
}

/// The UTxO under our block, for outputs the competing block spent, created, and created and
/// spent, each as a spent, a reference and a collateral input.
#[tokio::test(flavor = "multi_thread")]
async fn the_competing_blocks_utxo_changes_are_undone_for_every_kind_of_input() {
    let mut b = Battle::new(1).await;
    // An output with everything an output can carry, so a restored one that lost a part differs.
    let rich = TransactionOutput {
        datum: OutputDatum::InlineDatum {
            data: PlutusData::Integer(42.into()),
            // 42 in three bytes instead of two.
            raw_cbor: Some(vec![0x19, 0x00, 0x2a]),
        },
        // `[1, []]` with an indefinite inner array: not what a re-encoding would give.
        script_ref: Some(ScriptRef::NativeScript {
            script: NativeScript::ScriptAll(vec![]),
            raw_cbor: Some(vec![0x82, 0x01, 0x9f, 0xff]),
        }),
        ..output_to(&spender(), COIN)
    };
    let spent = funded(0x51);
    let original = {
        let mut ls = b.h.node.ledger_state.write().await;
        ls.utxo.utxo_set.insert(spent.clone(), rich);
        ls.utxo.utxo_set.lookup(&spent).expect("on chain")
    };
    assert!(original.script_ref.is_some() && original.datum != OutputDatum::None);
    let first = spend(spent.clone(), COIN, |_| {});
    let created_and_spent = first_output(&first);
    let second = spend(created_and_spent.clone(), COIN - FEE, |_| {});
    let created = first_output(&second);
    let competing = b.compete(vec![first, second]).await;

    {
        let ls = b.h.node.ledger_state.read().await;
        let seq = b.h.node.ledger_seq.read().await;
        let tip = LedgerView::tip(&ls);
        assert!(!tip.contains(&spent) && tip.contains(&created) && !tip.is_parent());
        let parent = ParentState::rebuild(&seq).expect("one block to undo");
        let view = LedgerView::parent(&ls, &parent).expect("that block is the tip");
        assert!(view.is_parent());
        assert_eq!(view.state().tip.point.hash(), Some(&b.parent.1));
        assert_eq!(
            view.lookup(&spent),
            Some(original),
            "the full original output"
        );
        assert!(view.contains(&spent));
        for absent in [&created, &created_and_spent] {
            assert_eq!(view.lookup(absent), None);
            assert!(!view.contains(absent));
        }
        assert!(view.contains(&funded(1)), "an output the block left alone");
        // The rebuilt state offers no UTxO of its own that could be read by mistake.
        assert!(view.state().utxo.utxo_set.is_absent());
    }

    let mut funds = 1..=9;
    let mut fund = || funded(funds.next().expect("enough funds"));
    let mut pooled = Vec::new();
    for (input, coin) in [
        (&spent, COIN),
        (&created, COIN - 2 * FEE),
        (&created_and_spent, COIN - FEE),
    ] {
        let used = vec![input.clone()];
        let reference = used.clone();
        pooled.push(spend(fund(), COIN, |body| {
            body.reference_inputs = reference
        }));
        pooled.push(spend(fund(), COIN, |body| body.collateral = used));
        // Not the competing block's own spend of it: that one is valid in our block too, and
        // creates its outputs there again.
        pooled.push(spend(input.clone(), coin, |body| {
            body.ttl = Some(SlotNo(EPOCH_LENGTH))
        }));
    }
    let theirs = hashes(&competing.transactions);
    assert!(hashes(&pooled).iter().all(|tx| !theirs.contains(tx)));
    b.pool(&pooled);

    let ours = b.win(&competing).await;

    assert_eq!(
        hashes(&ours.transactions),
        hashes(&pooled[..3]),
        "only the three that use the output the parent's UTxO holds"
    );
}

/// Each value the forge reads comes from the parent's state: the live ledger's is made wrong, one
/// at a time, and our block is the same valid one. (The switch to our block replaces the live
/// state with the rebuilt one, so the wrong value does not reach the apply.)
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_value_in_the_live_state_does_not_reach_our_block() {
    type Case = (&'static str, bool, fn(&mut LedgerState));
    let cases: [Case; 5] = [
        ("epoch nonce", true, |ls| {
            ls.consensus.epoch_nonce = Hash32::from_bytes([0xEE; 32]);
        }),
        ("stake", true, |ls| {
            let set = ls.epochs.snapshots.set.as_mut().expect("set");
            set.pool_stake.clear();
        }),
        ("block size", false, |ls| {
            ls.epochs.protocol_params.max_block_body_size = 1;
        }),
        ("fee parameters", false, |ls| {
            ls.epochs.protocol_params.min_fee_b = 5_000_000;
        }),
        ("era", false, |ls| ls.era = Era::Babbage),
    ];
    for (name, boundary, spoil) in cases {
        let mut b = Battle::new(1).await;
        let from = if boundary {
            EPOCH_LENGTH
        } else {
            b.parent.0 + 1
        };
        let slot = b.slot_from(from).await;
        let competing = b.compete_at(slot, vec![]).await;
        let pooled = spend(funded(1), COIN, |_| {});
        b.pool(std::slice::from_ref(&pooled));
        spoil(&mut *b.h.node.ledger_state.write().await);

        let ours = b.win(&competing).await;

        assert_eq!(ours.era, Era::Conway, "{name}");
        // The first block of an epoch takes no pooled transaction, and on the parent's state ours
        // is one: the live ledger is already in the new epoch.
        let expected = if boundary { vec![] } else { vec![pooled.hash] };
        assert_eq!(hashes(&ours.transactions), expected, "{name}");
    }
}

/// How far a script's validity bound may reach is counted from the parent. The parent is before the
/// one slot of the epoch where that horizon moves on by an epoch, the competing block is after it:
/// a bound in the epoch gained is past the horizon of the state our block builds on.
#[tokio::test(flavor = "multi_thread")]
async fn the_horizon_is_counted_from_the_parent() {
    let mut b = Battle::new(1).await;
    let (edge, horizon) = {
        let history = b.h.node.era_history.read().await;
        let at = |tip| {
            history
                .safe_zone_horizon_slot(SlotNo(tip))
                .expect("bounded")
        };
        let edge = (b.parent.0..EPOCH_LENGTH).find(|tip| at(tip + 1) != at(b.parent.0));
        let edge = edge.expect("the horizon moves after the parent, in its epoch");
        assert_eq!(at(edge + 1), at(edge) + EPOCH_LENGTH);
        (edge, at(edge))
    };
    let slot = b.slot_from(edge + 1).await;
    assert!(slot < EPOCH_LENGTH, "the epoch of the parent");
    let competing = b.compete_at(slot, vec![]).await;
    let mint = |fund, collateral, ttl| {
        let unit = Term::Const(Constant::Unit);
        let (fund, collateral) = (funded(fund), funded(collateral));
        let ttl = Some(SlotNo(ttl));
        signed_mint(&spender(), fund, collateral, &cost_models(), unit, ttl)
    };
    let past = mint(1, 2, horizon);
    let within = mint(3, 4, horizon - 1);
    b.pool(&[past, within.clone()]);

    let ours = b.win(&competing).await;

    assert_eq!(hashes(&ours.transactions), [within.hash]);
}

/// The leader check may use the tip exactly where the parent gives the same answer. Shown on real
/// blocks, for the slot of each one: inside an epoch both states give one nonce and one pool
/// distribution, and the blocks that crossed a boundary are not claimed to.
#[tokio::test(flavor = "multi_thread")]
async fn the_tip_answers_for_the_parent_only_inside_an_epoch() {
    let mut b = Battle::new(1).await;
    let pool = b.h.creds.pool_id;
    let mut tip = b.parent;
    let (mut inside, mut crossed) = (0, 0);
    for position in 2..14 {
        // Steps of 23 slots, so that some blocks cross an epoch boundary.
        let before = b.h.ledger_epoch().await;
        tip = extend(&mut b.h, tip.0 + 23, position, tip.1).await;
        let ls = b.h.node.ledger_state.read().await;
        let seq = b.h.node.ledger_seq.read().await;
        let parent = ParentState::rebuild(&seq).expect("a block to undo");
        let parent = parent.state();
        assert_eq!(parent.epoch.0, before);
        let keeps = keeps_leadership(&seq, &ls);
        assert_eq!(keeps, ls.epoch == parent.epoch, "slot {}", tip.0);
        if keeps {
            inside += 1;
            assert_eq!(
                ls.epoch_nonce_for_slot(tip.0),
                parent.epoch_nonce_for_slot(tip.0)
            );
            assert_eq!(
                ls.pool_distribution_for_slot(tip.0, &pool),
                parent.pool_distribution_for_slot(tip.0, &pool)
            );
            assert_ne!(
                ls.consensus.evolving_nonce, parent.consensus.evolving_nonce,
                "the two states do differ"
            );
        } else {
            crossed += 1;
        }
        drop(seq);
        drop(ls);
        // The harness pool has its stake in the snapshots only, so a boundary computes a `mark`
        // without it: give it back, or the pool leads nothing two epochs on.
        let mut ls = b.h.node.ledger_state.write().await;
        ls.epochs.snapshots.mark = ls.epochs.snapshots.set.clone();
    }
    assert!(
        inside >= 5 && crossed >= 2,
        "{inside} inside, {crossed} crossed"
    );
}

/// As the leadership check asks it.
fn keeps_leadership(seq: &LedgerSeq, ls: &LedgerState) -> bool {
    let facts = ForgeFacts::of(ls, &pool_credentials().0.pool_id);
    seq.newest_block_keeps_leadership(&facts.tip, facts.has_stake_snapshot)
}

/// Without a stake snapshot the distribution is read from the live delegations, which any block
/// can change: then the tip never answers for the parent.
#[tokio::test(flavor = "multi_thread")]
async fn the_tip_does_not_answer_without_a_stake_snapshot() {
    let mut b = Battle::new(1).await;
    b.compete(vec![]).await;
    let mut ls = b.h.node.ledger_state.write().await;
    let seq = b.h.node.ledger_seq.read().await;
    assert!(keeps_leadership(&seq, &ls));
    ls.epochs.snapshots.set = None;
    assert!(keeps_leadership(&seq, &ls), "`mark` stands in");
    ls.epochs.snapshots.mark = None;
    assert!(!keeps_leadership(&seq, &ls));
}

/// Right after the LedgerSeq was anchored on the competing block nothing can say what came before
/// it: no leader check and no block (Haskell's `TraceNoLedgerState`). A state rebuilt for one
/// block does not pair with a ledger at another.
#[tokio::test(flavor = "multi_thread")]
async fn no_block_without_the_parents_state() {
    let mut b = Battle::new(1).await;
    let competing = b.compete(vec![]).await;
    let stale = ParentState::rebuild(&*b.h.node.ledger_seq.read().await).expect("a block to undo");
    b.h.node.reanchor_ledger_seq("test").await;

    b.h.node.try_forge_block_at(competing.slot()).await;

    let metrics = &b.h.node.metrics;
    assert_eq!(metrics.leader_checks_total.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.blocks_forged.load(Ordering::Relaxed), 0);
    assert_eq!(b.tip().await, *competing.hash());

    let slot = competing.slot().0;
    extend(&mut b.h, slot + 1, 3, *competing.hash()).await;
    let ls = b.h.node.ledger_state.read().await;
    assert!(LedgerView::parent(&ls, &stale).is_none());
}

/// The higher counter wins the tie, but a certificate two ahead of the parent's is invalid: the
/// node is back on the competing block, whose counter still counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_two_ahead_wins_no_slot_battle() {
    let mut b = Battle::new(2).await;
    let competing = b.compete(vec![]).await;
    let pool = b.h.creds.pool_id;
    let ledger = b.h.node.ledger_state.clone();
    let counter = async || {
        let ls = ledger.read().await;
        ls.consensus.opcert_counters.get(&pool).copied()
    };
    let before = counter().await;
    b.h.node.consensus.set_strict_verification(true);

    b.h.node.try_forge_block_at(competing.slot()).await;

    let metrics = &b.h.node.metrics;
    assert_eq!(metrics.forge_slot_battles_total.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.forge_failures.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.blocks_forged.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.forge_race_lost.load(Ordering::Relaxed), 0);
    assert_eq!(b.tip().await, *competing.hash());
    assert_eq!(b.h.chain_db_tip_point().await, b.h.ledger_tip_point().await);
    assert_eq!(counter().await, before);
}

/// Our block loses the tie: it is stored, the competing block stays, and nothing leaves the pool.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_slot_battle_keeps_the_pool() {
    let mut b = Battle::new(0).await;
    let competing = b.compete(vec![]).await;
    let pooled = spend(funded(1), COIN, |_| {});
    b.pool(std::slice::from_ref(&pooled));

    b.h.node.try_forge_block_at(competing.slot()).await;

    let metrics = &b.h.node.metrics;
    assert_eq!(metrics.forge_slot_battles_total.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.forge_race_lost.load(Ordering::Relaxed), 1);
    assert_eq!(metrics.forge_deferred.load(Ordering::Relaxed), 0);
    assert_eq!(b.tip().await, *competing.hash());
    assert_eq!(b.h.node.mempool.tx_hashes_ordered(), [pooled.hash]);
}
