//! How far ahead a script transaction may reach, on every path that judges one.
//!
//! cardano-node cannot tell the time of a slot past its forecast horizon, and refuses a script
//! transaction that asks for it, in a block as in the mempool: `CollectErrors [BadTranslation
//! (TimeTranslationPastHorizon ..)]`. The horizon is that of `reconstructSummary`
//! (ouroboros-consensus 12.0.1 `HardFork/Combinator/State/Infra.hs` L194-310): the safe zone,
//! `3k/f` slots, counts from the tip, or from the start of the next era if that is known, and it
//! ends with an epoch.
//!
//! The chain here has epochs of 100 slots and a safe zone of 60, and every block is judged on a
//! tip before slot 40. So the horizon is slot 100 without a known fork, 200 with one at epoch 1,
//! and 1000 with one at epoch 9.

use dugite_ledger::state::FuturePParams;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::CostModels;
use dugite_primitives::transaction::Transaction;
use dugite_uplc::term::{Constant, Term};

use super::era_tag_tests::{build_node_with_triggers, triggers_up_to, Harness, EPOCH_LENGTH};
use super::forge_era_tests::signed_mint;
use super::forge_slot_battle_tests::{cost_models, funded};
use super::gap_bridge_tests::store_unapplied;
use super::startup_replay_tests::{extend, lsm_storage, output_to, spender};

const PV: u64 = 10;
const K: u64 = 10;

/// What the ledger knows of the hard fork to Dijkstra.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fork {
    NotVoted,
    /// For epoch 1, with this many blocks after the voting deadline.
    Voted(Option<u32>),
    /// By `TestDijkstraHardForkAtEpoch`.
    At(u64),
}

impl Fork {
    /// With the horizon that cardano-node has.
    const ALL: [(Fork, u64); 5] = [
        (Fork::NotVoted, EPOCH_LENGTH),
        // `guard $ shelleyAfterVoting >= fromIntegral k` (`ShelleyHFC.hs`, `shelleyTransition`).
        (Fork::Voted(Some(K as u32 - 1)), EPOCH_LENGTH),
        (Fork::Voted(Some(K as u32)), 2 * EPOCH_LENGTH),
        // A safeguard: no state is without the count today. No valid block is refused there.
        (Fork::Voted(None), 2 * EPOCH_LENGTH),
        (Fork::At(9), 10 * EPOCH_LENGTH),
    ];
}

/// A chain of one block, with what [`mint`] spends.
async fn chain(fork: Fork) -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, K, lsm_storage()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    {
        let mut ls = h.node.ledger_state.write().await;
        assert_eq!(ls.stability_window_3kf, 60);
        ls.epochs.protocol_params.cost_models = cost_models();
        for tag in [1, 2] {
            let output = output_to(&spender(), 10_000_000);
            ls.utxo.utxo_set.insert(funded(tag), output);
        }
        match fork {
            Fork::NotVoted => {}
            Fork::Voted(blocks) => {
                let mut pp = ls.epochs.protocol_params.clone();
                pp.protocol_version_major = 12;
                std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
                    FuturePParams::DefinitePParamsUpdate(Box::new(pp));
                ls.blocks_after_voting = blocks;
            }
            Fork::At(epoch) => {
                ls.hard_fork_triggers.insert(Era::Dijkstra, epoch);
            }
        }
    }
    h.node.reanchor_ledger_seq("test setup").await;
    (h, tip)
}

/// A script transaction that is valid before slot `ttl`.
fn mint(ttl: u64) -> Transaction {
    let unit = Term::Const(Constant::Unit);
    let (fund, collateral) = (funded(1), funded(2));
    let ttl = Some(SlotNo(ttl));
    signed_mint(&spender(), fund, collateral, &cost_models(), unit, ttl)
}

/// The bytes of a block with `txs` on `parent`.
async fn block_on(
    h: &mut Harness,
    parent: (u64, Hash32),
    block_no: u64,
    from: u64,
    txs: Vec<Transaction>,
) -> Vec<u8> {
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, from, from + 60, block_no, parent.1)
        .await;
    h.forge_at_with_txs(Era::Conway, PV, slot, block_no, parent.1, txs)
        .await
}

fn point((slot, hash): (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(slot), hash)
}

/// The paths a block is validated on for the first time.
#[derive(Clone, Copy, Debug)]
enum Path {
    /// `apply_fetched_block`.
    Tip,
    /// As the first block of another chain that the node switches to, for its length at the
    /// latest.
    ForkSwitch,
    /// `handle_ledger_rollback` of a ledger that is behind the store.
    GapBridge,
    /// `replay_ledger_from_storage`.
    Startup,
}

/// Whether a block with `tx` is adopted.
async fn is_adopted(path: Path, fork: Fork, tx: Transaction) -> bool {
    let (mut h, tip) = chain(fork).await;
    let in_reach = |tip: u64| {
        assert!(
            tip < 40,
            "{path:?}: a tip at slot {tip} has another horizon"
        )
    };
    in_reach(tip.0);
    let block = match path {
        Path::Tip => {
            let cbor = block_on(&mut h, tip, 2, tip.0 + 1, vec![tx]).await;
            let block = h.deliver(&cbor).await;
            (block.slot().0, *block.hash())
        }
        Path::ForkSwitch => {
            let ours = extend(&mut h, tip.0 + 1, 2, tip.1).await;
            let cbor = block_on(&mut h, tip, 2, ours.0 + 1, vec![tx]).await;
            let first = h.deliver(&cbor).await;
            let first = (first.slot().0, *first.hash());
            let cbor = block_on(&mut h, first, 3, first.0 + 1, vec![]).await;
            let second = h.deliver(&cbor).await;
            (second.slot().0, *second.hash())
        }
        Path::GapBridge => {
            let block = store_unapplied(&mut h, tip, 2, vec![tx]).await;
            h.node.handle_ledger_rollback(&point(block)).await;
            block
        }
        Path::Startup => {
            h.node.save_ledger_snapshot().await;
            // The start is at a snapshot k blocks deep.
            let mut parent = tip;
            for block_no in 2..2 + K {
                parent = extend(&mut h, parent.0 + 1, block_no, parent.1).await;
            }
            in_reach(parent.0);
            let block = store_unapplied(&mut h, parent, 2 + K, vec![tx]).await;
            // The triggers are not in the snapshot, they come from the configuration.
            let mut triggers = triggers_up_to(Era::Conway);
            if let Fork::At(epoch) = fork {
                triggers.insert(Era::Dijkstra, epoch);
            }
            let start =
                |dir: &std::path::Path| build_node_with_triggers(dir, lsm_storage(), &triggers);
            h = super::rollback_window_tests::restart_with(h, start).await.0;
            // An epoch shorter than two safe zones has no slot after its voting deadline
            // (Haskell's Word64 subtraction wraps), so the count is still that of the snapshot.
            if let Fork::Voted(blocks) = fork {
                let ls = h.node.ledger_state.read().await;
                assert_eq!(ls.blocks_after_voting, blocks);
            }
            let at = h.ledger_tip_point().await;
            assert!([point(parent), point(block)].contains(&at), "{at:?}");
            block
        }
    };
    h.ledger_tip_point().await == point(block)
}

/// The last slot before the horizon is taken and the horizon itself is refused, on every path.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_may_reach_as_far_as_cardano_node_allows() {
    for path in [Path::Tip, Path::ForkSwitch, Path::GapBridge, Path::Startup] {
        for (fork, horizon) in Fork::ALL {
            for (ttl, want) in [(horizon - 1, true), (horizon, false)] {
                let adopted = is_adopted(path, fork, mint(ttl)).await;
                assert_eq!(adopted, want, "{path:?}, {fork:?}, valid before {ttl}");
            }
        }
    }
}

/// When the forger chooses the transactions of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Chosen {
    /// `Forger::forge`.
    InTheSlot,
    /// `Forger::prepare`.
    Before,
    /// `Forger::prepare`, for a slot of the next epoch.
    InTheEpochBefore,
}

async fn set_cost_models(h: &Harness, models: CostModels) {
    let mut ls = h.node.ledger_state.write().await;
    ls.epochs.protocol_params.cost_models = models;
}

/// Whether the forger takes `tx` into its block.
async fn is_forged(chosen: Chosen, fork: Fork, tx: Transaction) -> bool {
    let (mut h, mut tip) = chain(fork).await;
    let mut block_no = 2;
    let mut from = tip.0 + 1;
    if chosen == Chosen::InTheEpochBefore {
        // The scripts of a pooled transaction do not run again while the cost models are those
        // that the pool was last judged by. This one was never judged, so they have to be others.
        set_cost_models(&h, CostModels::default()).await;
        // Leadership is known 60 slots ahead.
        while tip.0 < EPOCH_LENGTH - 30 {
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
            block_no += 1;
        }
        set_cost_models(&h, cost_models()).await;
        from = EPOCH_LENGTH;
    }
    assert!(tip.0 < EPOCH_LENGTH);
    h.enable_forging().await;
    let added = h.node.mempool.add_tx(tx.hash, tx.clone(), 300);
    added.expect("pooled");
    h.node.copy_ledger_for_forger().await;
    let forging = h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    let forger = h.node.forger();
    let leads = |slot: &u64| {
        let leads = forger
            .context
            .leads_ahead(session.credentials(), SlotNo(*slot));
        leads.is_some()
    };
    let slot = SlotNo((from..=tip.0 + 60).find(leads).expect("a slot we lead"));
    if chosen != Chosen::InTheSlot {
        forger.prepare(&session, slot, &|| false).await;
        // What is not prepared is not there to be taken.
        h.node.mempool.remove_tx(&tx.hash);
    }
    let block = h.node.forger().forge(&session, slot).await.expect("forged");
    assert_eq!(block.slot(), slot);
    block.transactions.iter().any(|other| other.hash == tx.hash)
}

/// The forger takes what a block may hold, and no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_may_reach_as_far() {
    let mut cases = Vec::new();
    for chosen in [Chosen::InTheSlot, Chosen::Before] {
        cases.extend(Fork::ALL.map(|(fork, horizon)| (chosen, fork, horizon)));
    }
    // The tip is in the last 30 slots of its epoch, so the safe zone ends in the next one. What
    // a fork at its end would bring is no matter here: such a block has no transactions.
    cases.extend([
        (Chosen::InTheEpochBefore, Fork::NotVoted, 2 * EPOCH_LENGTH),
        (Chosen::InTheEpochBefore, Fork::At(9), 10 * EPOCH_LENGTH),
    ]);
    for (chosen, fork, horizon) in cases {
        for (ttl, want) in [(horizon - 1, true), (horizon, false)] {
            let taken = is_forged(chosen, fork, mint(ttl)).await;
            assert_eq!(taken, want, "{chosen:?}, {fork:?}, valid before {ttl}");
        }
    }
}
