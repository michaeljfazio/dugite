//! How long after the start of its slot a block is made when the mempool is full and a block was
//! applied just before.
//!
//! cardano-node judges the mempool again on a thread of its own (`forkSyncStateOnTipPointChange`),
//! and a forger takes what it has judged in 0.1 s (`unpreparedTimeLimit`, `NodeKernel/Forge.hs`).

use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::*;
use dugite_primitives::value::{Lovelace, Value};

use super::era_tag_tests::Harness;
use super::forge_cost_tests::heap_in_use;
use super::mempool_capacity_tests::{output, params, tx_bytes, txin, Shape, CONWAY, FUND};
use super::pool_sync_tests::{conflicting, deliver, in_step, submit_tx};
use super::startup_replay_tests::{lsm_storage, output_to, spender};

const PV: u64 = 10;
/// What a mempool holds from Dijkstra on: two blocks of 64 512 bytes and two endorser blocks.
const POOL_BYTES: u32 = 25_294_848;

/// What the mempool is full of.
#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    /// Payments with a datum of this many bytes, or none.
    Payment(usize),
    /// Mints under a script, with this many reference inputs that hold a script.
    Script(u32),
}

/// The `i`-th transaction, which spends `txin(i, 0x10)`.
pub(super) fn transaction(kind: Kind, i: u32) -> (Transaction, usize) {
    let bytes = match kind {
        Kind::Script(reference_inputs) => {
            let shape = Shape {
                fee: 2_000_000,
                ex_units: Some(ExUnits {
                    mem: 1_000,
                    steps: 500_000,
                }),
                reference_inputs,
                datum_len: 0,
            };
            tx_bytes(i, shape, &params())
        }
        Kind::Payment(datum) => {
            let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
            tx.era = Era::Conway;
            tx.is_valid = true;
            tx.body.inputs = vec![txin(i, 0x10)];
            tx.body.outputs = vec![output_to(&spender(), FUND - 2_000_000)];
            if datum > 0 {
                tx.body.outputs[0].datum = OutputDatum::InlineDatum {
                    data: PlutusData::List(vec![PlutusData::Bytes(vec![7; 64]); datum / 66]),
                    raw_cbor: None,
                };
            }
            tx.body.fee = Lovelace(2_000_000);
            let bytes = dugite_serialization::encode_transaction(&tx);
            let id = dugite_serialization::decode_transaction(CONWAY, &bytes)
                .unwrap()
                .hash;
            let key = super::mempool_capacity_tests::sk();
            tx.witness_set.vkey_witnesses = vec![VKeyWitness {
                vkey: key.verification_key().to_bytes().to_vec(),
                signature: key.sign(id.as_bytes()),
            }];
            dugite_serialization::encode_transaction(&tx)
        }
    };
    let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
    (tx, bytes.len())
}

/// A node whose mempool is full, or has `limit` transactions.
pub(super) async fn node_with_a_full_pool(kind: Kind, limit: u32) -> (Harness, (u64, Hash32), u32) {
    let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    let pool = Arc::clone(&h.node.mempool);
    pool.set_capacity_override(Some(POOL_BYTES));
    {
        let mut ls = h.node.ledger_state.write().await;
        let ours = params();
        let theirs = &mut ls.epochs.protocol_params;
        theirs.cost_models = ours.cost_models;
        theirs.max_block_body_size = 65_536;
        theirs.max_tx_size = 16_384;
        theirs.max_block_ex_units = ExUnits {
            mem: 1 << 40,
            steps: 1 << 50,
        };
        for r in 0..8 {
            let mut held = output(
                super::mempool_capacity_tests::key_address(),
                Value::lovelace(50_000_000),
            );
            held.script_ref = Some(ScriptRef::PlutusV3(vec![0x4d; 100]));
            ls.utxo.utxo_set.insert(txin(r, 0x30), held);
        }
    }
    h.node.mempool_follows_the_ledger().await;
    // As after a block with these parameters: the scripts need not run again.
    let params = h
        .node
        .ledger_state
        .read()
        .await
        .epochs
        .protocol_params
        .clone();
    h.node.pool_sync.set_basis(&params);
    let mut ls = h.node.ledger_state.write().await;
    let mut added = 0;
    while added < limit {
        let (tx, size) = transaction(kind, added);
        let address = super::mempool_capacity_tests::key_address;
        let set = &mut ls.utxo.utxo_set;
        set.insert(txin(added, 0x10), output(address(), Value::lovelace(FUND)));
        set.insert(
            txin(added, 0x11),
            output(address(), Value::lovelace(20_000_000)),
        );
        if pool.add_tx(tx.hash, tx, size).is_err() {
            break;
        }
        added += 1;
    }
    drop(ls);
    // The pool gets its ledger, as it would have with its first submitter.
    h.node.pool_sync.ledger_moved(&[]).await;
    assert_eq!(h.node.mempool.len(), added as usize);
    (h, tip, added)
}

/// Give the node's ledger the accounts, the pools, the governance state and the UTxO set of a real
/// ledger: `state.bin` and `utxo-store` in this directory, a copy that may be written to. The
/// chain, and who leads it, stay the test's.
async fn of_the_size_of(h: &Harness, dir: &std::path::Path) {
    let mut real = dugite_ledger::LedgerState::load_snapshot(&dir.join("state.bin")).unwrap();
    let Point::Specific(slot, _) = real.tip.point else {
        panic!("a real ledger has a tip");
    };
    let store = dugite_ledger::utxo_store::UtxoStore::open_from_snapshot(
        dir.join("utxo-store"),
        &format!("slot-{}", slot.0),
    );
    real.attach_utxo_store(store.unwrap()).unwrap();
    let mut ls = h.node.ledger_state.write().await;
    let mut funded = Vec::new();
    ls.utxo
        .utxo_set
        .scan_all(|input, output| funded.push((input.clone(), output.clone())));
    let ours = std::mem::replace(&mut ls.certs, real.certs);
    let ours = ours.pool_params.iter().map(|(k, v)| (*k, v.clone()));
    Arc::make_mut(&mut ls.certs.pool_params).extend(ours);
    ls.gov = real.gov;
    ls.utxo.utxo_set = real.utxo.utxo_set;
    for (input, output) in funded {
        ls.utxo.utxo_set.insert(input, output);
    }
    println!(
        "COST ledger: {} outputs, {} accounts, {} pools",
        ls.utxo.utxo_set.len(),
        ls.certs.reward_accounts.len(),
        ls.certs.pool_params.len()
    );
    let anchor = ls.clone_without_utxos();
    h.node.ledger_seq.write().await.reset_anchor(anchor);
}

/// Gives the ledger of `h` what a made one of mainnet's size has, with the rewards that the next
/// epoch change pays. Its pool keeps most of the stake, so that it still leads.
async fn of_the_made_size(h: &Harness) {
    use super::forge_cost_tests::{ledger_before_an_epoch_change, MAINNET};
    let made = ledger_before_an_epoch_change(&MAINNET, 2_000);
    let mut ls = h.node.ledger_state.write().await;
    let ours = ls.epochs.snapshots.mark.take().expect("its pool");
    ls.certs = made.certs;
    let pools = ours.pool_params.iter().map(|(k, v)| (*k, v.clone()));
    Arc::make_mut(&mut ls.certs.pool_params).extend(pools);
    ls.gov = made.gov;
    let params = ls.epochs.protocol_params.clone();
    ls.epochs = made.epochs;
    ls.epochs.prev_protocol_params = params.clone();
    ls.epochs.protocol_params = params;
    ls.consensus.epoch_blocks_by_pool = made.consensus.epoch_blocks_by_pool;
    ls.consensus.epoch_block_count = made.consensus.epoch_block_count;
    let snapshots = &mut ls.epochs.snapshots;
    for snapshot in [&mut snapshots.mark, &mut snapshots.set, &mut snapshots.go] {
        let snapshot = snapshot.as_mut().expect("a snapshot");
        for (pool, registration) in ours.pool_params.iter() {
            let stake = Lovelace(1_000_000_000_000_000_000);
            snapshot.pool_stake.insert(*pool, stake);
            Arc::make_mut(&mut snapshot.pool_params).insert(*pool, registration.clone());
        }
    }
    println!("COST ledger: {} accounts", ls.certs.reward_accounts.len());
    let anchor = ls.clone_without_utxos();
    h.node.ledger_seq.write().await.reset_anchor(anchor);
}

/// Our block in the first slot after `tip` that we lead: how long after the start of that slot it
/// is announced, and how many transactions it has. They are chosen before the slot.
async fn ours(h: &mut Harness, tip: (u64, Hash32)) -> (Duration, usize, (u64, Hash32)) {
    for slot in tip.0 + 1..tip.0 + 200 {
        let start = Instant::now();
        h.node.copy_ledger_for_forger().await;
        let copied = start.elapsed();
        let forging = h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        let start = Instant::now();
        let forger = h.node.forger();
        forger.prepare(&session, SlotNo(slot), &|| false).await;
        let prepared = start.elapsed();
        drop(session);
        let start = Instant::now();
        h.node.forge_on_copies_at(SlotNo(slot)).await;
        let took = start.elapsed();
        let Point::Specific(at, hash) = h.ledger_tip_point().await else {
            continue;
        };
        if at.0 == slot {
            let stored = h.node.chain_db.read().await.get_block(&hash);
            let txs = h.decode(&stored.unwrap().unwrap()).unwrap().transactions;
            println!("COST the copy {copied:?}, preparing {prepared:?}");
            return (took, txs.len(), (slot, hash));
        }
    }
    panic!("no slot was ours");
}

/// `DUGITE_LEDGER_DIR` names the directory of a real ledger ([`of_the_size_of`]), if any.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement on a pool of 25 MB, meaningful in release only"]
async fn delay_of_a_forged_block_behind_a_full_pool() {
    let real = std::env::var_os("DUGITE_LEDGER_DIR").map(std::path::PathBuf::from);
    for kind in [
        Kind::Payment(15_000),
        Kind::Payment(0),
        Kind::Script(1),
        Kind::Script(8),
    ] {
        let (mut h, tip, added) = node_with_a_full_pool(kind, u32::MAX).await;
        if let Some(dir) = &real {
            of_the_size_of(&h, dir).await;
        }
        println!("COST {kind:?}: {added} pooled");
        let last = *h.node.mempool.tx_hashes_ordered().last().unwrap();
        let last = h.node.mempool.remove_tx(&last).expect("pooled");
        // The node removes nothing outside of a pass.
        h.node.pool_sync.ledger_moved(&[]).await;
        h.node.pool_sync.test.in_background.store(true, SeqCst);

        let start = Instant::now();
        let tip = deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
        let behind = Instant::now();
        println!("COST   a block, with its making: {:?}", start.elapsed());
        let submitted = submit_tx(&h, (*last).clone());
        // Let the pass begin, and the submitter find the pool behind.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let busy = h.node.pool_sync.is_busy();
        let (took, txs, tip) = ours(&mut h, tip).await;
        println!("COST   our block, {txs} txs: {took:?} (judging the pool: {busy})");
        submitted.await.unwrap();
        println!(
            "COST   a submitter was in after {:?} at most, our block in between",
            behind.elapsed()
        );
        in_step(&h).await;

        let tip = deliver(&mut h, tip, 4, vec![]).await;
        let behind = Instant::now();
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 5, tip.1)
            .await;
        let busy = h.node.pool_sync.is_busy();
        let start = Instant::now();
        let block = h.deliver(&cbor).await;
        assert_eq!(
            h.ledger_tip_point().await,
            Point::Specific(SlotNo(slot), *block.hash())
        );
        println!(
            "COST   the next block: {:?} (judging the pool: {busy})",
            start.elapsed()
        );
        in_step(&h).await;
        println!(
            "COST   in step {:?} after the first of two blocks",
            behind.elapsed()
        );

        let before = heap_in_use();
        let mut copies = Vec::new();
        let start = Instant::now();
        let ls = h.node.ledger_state.read().await;
        for _ in 0..10 {
            copies.push(ls.clone_for_mempool());
        }
        drop(ls);
        let took = start.elapsed() / 10;
        let kib = |from: Option<usize>| {
            let used = from.zip(heap_in_use());
            used.map(|(a, b)| b.saturating_sub(a) >> 10)
        };
        println!(
            "COST   a copy of the ledger: {took:?}, {:?} KiB for ten",
            kib(before)
        );
        let before = heap_in_use();
        let tip = (slot, *block.hash());
        deliver(&mut h, tip, 6, vec![conflicting(added - 2)]).await;
        println!(
            "COST   and a block applied beside them: {:?} KiB more",
            kib(before)
        );
        in_step(&h).await;
    }
}

/// What a copy per block costs a UTxO set in memory, of the size of the one in `DUGITE_LEDGER_DIR`.
#[test]
#[ignore = "a measurement on a real ledger, meaningful in release only"]
fn cost_of_a_copy_of_a_utxo_set_in_memory() {
    const CHANGES: usize = 600;
    const BLOCKS: usize = 200;
    let dir = std::env::var_os("DUGITE_LEDGER_DIR").map(std::path::PathBuf::from);
    let dir = dir.expect("DUGITE_LEDGER_DIR");
    let real = dugite_ledger::LedgerState::load_snapshot(&dir.join("state.bin")).unwrap();
    let Point::Specific(slot, _) = real.tip.point else {
        panic!("a real ledger has a tip");
    };
    let snapshot = format!("slot-{}", slot.0);
    let store =
        dugite_ledger::utxo_store::UtxoStore::open_from_snapshot(dir.join("utxo-store"), &snapshot);
    let mut stored = real;
    stored.attach_utxo_store(store.unwrap()).unwrap();
    let mut set = dugite_ledger::utxo::UtxoSet::new();
    let mut spent = Vec::new();
    let mut n = 0;
    stored.utxo.utxo_set.scan_all(|input, output| {
        if n % 8 == 0 && spent.len() < 3 * CHANGES * BLOCKS {
            spent.push(input.clone());
        }
        n += 1;
        set.insert(input.clone(), output.clone());
    });
    println!("COST {} outputs in memory", set.len());
    assert_eq!(spent.len(), 3 * CHANGES * BLOCKS);
    let mut spent = spent.into_iter();
    // A block spends so many outputs and makes as many.
    let mut blocks = |set: &mut dugite_ledger::utxo::UtxoSet, copy: bool| {
        let mut kept = None;
        let start = Instant::now();
        for _ in 0..BLOCKS {
            if copy {
                kept = Some(set.as_it_is());
            }
            for mut input in spent.by_ref().take(CHANGES) {
                let output = set.remove(&input).expect("unspent");
                input.index += 1000;
                set.insert(input, output);
            }
        }
        drop(kept);
        start.elapsed() / BLOCKS as u32
    };
    println!("COST   a block, no copy: {:?}", blocks(&mut set, false));
    let start = Instant::now();
    set.share();
    println!("COST   shared once: {:?}", start.elapsed());
    println!("COST   a block, shared: {:?}", blocks(&mut set, false));
    println!("COST   a block and a copy: {:?}", blocks(&mut set, true));
}

/// What an epoch change costs on the real ledger in `DUGITE_LEDGER_DIR`, and what the two copies
/// that a forger beside the run loop would keep add to it: in time, and in memory.
///
/// The blocks are empty, and nobody signed them. One comes every 20 slots, so that the rewards
/// are computed piece by piece as on the chain.
#[test]
#[ignore = "a measurement on a real ledger, meaningful in release only"]
fn cost_of_an_epoch_change_on_a_real_ledger() {
    use dugite_ledger::BlockValidationMode::ApplyOnly;
    let _support = dugite_serialization::supported::for_tests::support_dijkstra();
    let dir = std::env::var_os("DUGITE_LEDGER_DIR").map(std::path::PathBuf::from);
    let dir = dir.expect("DUGITE_LEDGER_DIR");
    let kib = |from: Option<usize>, to: Option<usize>| {
        from.zip(to).map(|(a, b)| (b as i64 - a as i64) >> 10)
    };
    for keep in [0, 2] {
        let mut ls = dugite_ledger::LedgerState::load_snapshot(&dir.join("state.bin")).unwrap();
        let Point::Specific(slot, mut prev) = ls.tip.point else {
            panic!("a real ledger has a tip");
        };
        let store = dugite_ledger::utxo_store::UtxoStore::open_from_snapshot(
            dir.join("utxo-store"),
            &format!("slot-{}", slot.0),
        );
        ls.attach_utxo_store(store.unwrap()).unwrap();
        let first = ls.first_slot_of_epoch(ls.epoch.0 + 1);
        println!(
            "COST keep {keep}: era {:?}, version {}, epoch {}, {} slots before its end, {} accounts",
            ls.era,
            ls.epochs.protocol_params.protocol_version_major,
            ls.epoch.0,
            first - slot.0,
            ls.certs.reward_accounts.len()
        );
        let mut kept = std::collections::VecDeque::new();
        let (mut blocks, mut copies, mut drops) = (vec![], vec![], vec![]);
        let mut number = ls.tip.block_number.0;
        let mut apply = |ls: &mut dugite_ledger::LedgerState, slot: u64| {
            number += 1;
            let mut block = super::mempool_state_tests::block(slot, number, prev, &[]);
            block.era = ls.era_at_slot_after_tick(slot);
            prev = block.header.header_hash;
            let start = Instant::now();
            ls.apply_block(&block, ApplyOnly).unwrap();
            let applied = start.elapsed();
            if keep > 0 {
                let start = Instant::now();
                kept.push_back(ls.clone_for_mempool());
                copies.push(start.elapsed());
                if kept.len() > keep {
                    let start = Instant::now();
                    drop(kept.pop_front());
                    drops.push(start.elapsed());
                }
            }
            applied
        };
        let mut at = slot.0 + 20;
        while at < first {
            blocks.push(apply(&mut ls, at));
            at += 20;
        }
        let pool = *ls.certs.pool_params.keys().next().unwrap();
        for slot in [first, first + 1] {
            let start = Instant::now();
            let facts = super::forge_check::ForgeFacts::of(&ls, &pool);
            assert_eq!(facts.epoch_of_slot(slot), ls.epoch.0 + 1);
            println!("COST   facts for slot {slot}: {:?}", start.elapsed());
        }
        // What the forger does for our first block of the epoch.
        let copy = ls.clone_for_mempool();
        let start = Instant::now();
        let ticked = copy.ticked_to_later_epoch(SlotNo(first));
        println!("COST   the epoch change on a copy: {:?}", start.elapsed());
        let before = heap_in_use();
        let boundary = apply(&mut ls, first);
        let after = heap_in_use();
        if let Some(ticked) = ticked {
            let ticked = ticked.unwrap();
            let seen = |ls: &dugite_ledger::LedgerState| {
                let (c, e, g) = (&ls.certs, &ls.epochs, &ls.gov.governance);
                let pools = (c.pool_params.clone(), c.future_pool_params.clone());
                let keys = (c.vrf_key_hashes.clone(), c.bls_key_hashes.clone());
                let deposits = (c.stake_key_deposits.clone(), c.total_stake_key_deposits);
                let pots = (e.treasury, e.reserves, ls.epoch);
                let gov = dugite_ledger::state::GovernanceState {
                    drep_pulsing_state: None,
                    ..(**g).clone()
                };
                let retiring = c.pending_retirements.clone();
                let params = e.protocol_params.clone();
                (
                    (c.reward_accounts.clone(), c.delegations.clone(), retiring),
                    (pools, keys, deposits),
                    (pots, params, gov),
                )
            };
            let (ours, chains) = (seen(&ticked), seen(&ls));
            assert!(ours.0 == chains.0, "the accounts");
            assert!(ours.1 == chains.1, "the pools");
            assert!(ours.2 == chains.2, "the pots, parameters or governance");
        }
        let next: Vec<_> = (1..=3).map(|i| apply(&mut ls, first + 20 * i)).collect();
        let later = heap_in_use();
        blocks.sort();
        copies.sort();
        drops.sort();
        let of = |v: &[Duration]| v.first().map(|_| (v[v.len() / 2], v[v.len() - 1]));
        println!(
            "COST   {} blocks, median and most: {:?}",
            blocks.len(),
            of(&blocks)
        );
        println!("COST   first block of the epoch: {boundary:?}, then {next:?}");
        println!(
            "COST   a copy, median and most: {:?}, its end: {:?}",
            of(&copies),
            of(&drops)
        );
        println!(
            "COST   memory: {:?} KiB more after the first block, {:?} after three more",
            kib(before, after),
            kib(before, later)
        );
    }
}

/// The same on a made ledger: of the size of the real one in `DUGITE_LEDGER_DIR`, to see what the
/// made one is worth, of a tenth of mainnet, and of mainnet.
#[test]
#[ignore = "a measurement on 1.4M accounts, meaningful in release only"]
fn cost_of_an_epoch_change_on_a_made_ledger() {
    use super::forge_cost_tests::{ledger_before_an_epoch_change, Size, MAINNET};
    use dugite_ledger::BlockValidationMode::ApplyOnly;
    let _support = dugite_serialization::supported::for_tests::support_dijkstra();
    let mut sizes = vec![];
    if let Some(dir) = std::env::var_os("DUGITE_LEDGER_DIR") {
        let state = std::path::PathBuf::from(dir).join("state.bin");
        let real = dugite_ledger::LedgerState::load_snapshot(&state).unwrap();
        let gov = &real.gov.governance;
        let of_drep = gov.dreps.values().map(|d| d.delegs.len() as u32);
        let votes: usize = gov.votes_by_action.values().map(|v| v.len()).sum();
        sizes.push(Size {
            accounts: real.certs.reward_accounts.len() as u32,
            pool_delegations: real.certs.delegations.len() as u32,
            drep_delegations: gov.vote_delegations.len() as u32,
            largest_drep: of_drep.max().unwrap_or(0),
            dreps: gov.dreps.len() as u32,
            pools: real.certs.pool_params.len() as u32,
            proposals: gov.proposals.len() as u32,
            votes_per_proposal: (votes.checked_div(gov.proposals.len()).unwrap_or(0))
                .min(gov.dreps.len()) as u32,
        });
    }
    sizes.push(Size {
        accounts: MAINNET.accounts / 10,
        pool_delegations: MAINNET.pool_delegations / 10,
        drep_delegations: MAINNET.drep_delegations / 10,
        largest_drep: MAINNET.largest_drep / 10,
        ..MAINNET
    });
    sizes.push(MAINNET);
    for size in sizes {
        let heap = heap_in_use();
        let start = Instant::now();
        let ls = ledger_before_an_epoch_change(&size, 2_000);
        println!("COST {size:?}, made in {:?}", start.elapsed());
        let mib = heap_in_use()
            .zip(heap)
            .map(|(b, a)| b.saturating_sub(a) >> 20);
        println!("COST   {mib:?} MiB");
        let first = ls.first_slot_of_epoch(ls.epoch.0 + 1);
        let rewards: u64 = ls.certs.reward_accounts.values().map(|r| r.0).sum();
        let (mut ticks, mut firsts, mut seconds) = (vec![], vec![], vec![]);
        for _ in 0..10 {
            let mut copy = ls.clone_for_mempool();
            let start = Instant::now();
            let ticked = copy.ticked_to_later_epoch(SlotNo(first)).unwrap().unwrap();
            ticks.push(start.elapsed());
            drop(ticked);
            let number = copy.tip.block_number.0;
            let mut prev = *copy.tip.point.hash().unwrap();
            for (i, times) in [(0, &mut firsts), (1, &mut seconds)] {
                let slot = first + 20 * i;
                let mut block = super::mempool_state_tests::block(slot, number + 1 + i, prev, &[]);
                block.era = copy.era_at_slot_after_tick(slot);
                prev = block.header.header_hash;
                let start = Instant::now();
                copy.apply_block(&block, ApplyOnly).unwrap();
                times.push(start.elapsed());
            }
            let now: u64 = copy.certs.reward_accounts.values().map(|r| r.0).sum();
            assert!(now > rewards, "the epoch change pays rewards");
            assert_eq!(copy.epoch.0, ls.epoch.0 + 1);
        }
        for (what, mut times) in [
            ("the epoch change on a copy", ticks),
            ("the first block of the epoch", firsts),
            ("the second", seconds),
        ] {
            times.sort();
            println!(
                "COST   {what}, 10 times: {:?} to {:?}, median {:?}",
                times[0], times[9], times[5]
            );
        }
    }
}

/// Our slot in the first seconds of an epoch, on the accounts of a real ledger: before the
/// epoch has a block, and while a peer's first one is applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement on a real ledger, meaningful in release only"]
async fn delay_of_a_forged_block_at_an_epoch_change() {
    use super::era_tag_tests::EPOCH_LENGTH;
    let dir = std::env::var_os("DUGITE_LEDGER_DIR").map(std::path::PathBuf::from);
    let dir = dir.expect("DUGITE_LEDGER_DIR");
    for first_is_ours in [true, false] {
        let (mut h, tip, _) = node_with_a_full_pool(Kind::Payment(0), 100).await;
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, tip.0 + 1, EPOCH_LENGTH, 2, tip.1)
            .await;
        let last = *h.deliver(&cbor).await.hash();
        assert_eq!(
            h.ledger_tip_point().await,
            Point::Specific(SlotNo(slot), last)
        );
        of_the_size_of(&h, &dir).await;
        let mut tip = (EPOCH_LENGTH - 1, last);
        if !first_is_ours {
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, PV, EPOCH_LENGTH, EPOCH_LENGTH + 200, 3, last)
                .await;
            let start = Instant::now();
            tip = (slot, *h.deliver(&cbor).await.hash());
            println!(
                "COST a peer's first block of the epoch: {:?}",
                start.elapsed()
            );
        }
        let (took, txs, tip) = ours(&mut h, tip).await;
        println!(
            "COST ours, first of the epoch {first_is_ours}, {txs} txs, slot {}: {took:?}",
            tip.0
        );
    }
}

/// Our slot comes while a peer's block is applied, the first one of an epoch, on the accounts of
/// the real ledger in `DUGITE_LEDGER_DIR`, or else on a made one of mainnet's size: how late the check is, and when the block is made and on the chain or lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement on a real ledger, meaningful in release only"]
async fn delay_of_a_forged_block_during_an_epoch_change() {
    use super::era_tag_tests::EPOCH_LENGTH;
    let dir = std::env::var_os("DUGITE_LEDGER_DIR").map(std::path::PathBuf::from);
    let (mut h, tip, _) = node_with_a_full_pool(Kind::Payment(0), 100).await;
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, EPOCH_LENGTH, 2, tip.1)
        .await;
    let last = *h.deliver(&cbor).await.hash();
    match &dir {
        Some(dir) => of_the_size_of(&h, dir).await,
        None => of_the_made_size(&h).await,
    }
    let (first, cbor) = h
        .honest_leader_block(Era::Conway, PV, EPOCH_LENGTH, EPOCH_LENGTH + 200, 3, last)
        .await;
    let leads = super::forging_reload_tests::leader_slot(&h, first + 1).await;
    h.node.copy_ledger_for_forger().await;
    let mut forger = h.node.new_forger();
    let forging = h.node.forging.clone();
    let start = Instant::now();
    let ours = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let session = forging.begin().await.expect("credentials");
        let start = Instant::now();
        let ours = forger.forge(&session, SlotNo(leads)).await;
        (ours, start.elapsed())
    });
    h.deliver(&cbor).await;
    println!("COST the peer's block: {:?}", start.elapsed());
    let (ours, took) = ours.await.unwrap();
    let ours = ours.expect("a slot of ours");
    println!(
        "COST ours is made in {took:?}, {} txs",
        ours.transactions.len()
    );
    let (processed, _) = tokio::sync::oneshot::channel();
    let hash = *ours.hash();
    let own = super::forge_task::OwnBlock {
        block: ours,
        processed,
    };
    let start = Instant::now();
    h.node.apply_own_block(own).await;
    let won = h.ledger_tip_point().await.hash() == Some(&hash);
    println!(
        "COST the run loop has it for {:?}, on the chain: {won}",
        start.elapsed()
    );
}
