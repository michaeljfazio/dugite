//! The stake kept block by block (`stake_map` and `ptr_stake`) against the stake added up
//! from the whole UTxO set.
//!
//! No epoch boundary adds it up again: after a start, only the steps of the blocks move it.
//! A difference would give a wrong leader schedule and wrong rewards two epochs later.

use std::collections::HashMap;
use std::path::Path;

use super::epoch::StakeOfOutputs;
use super::tests::{gov_import::base_hs, make_test_block, LogCapture};
use super::*;
use crate::ledger_seq::LedgerSeq;
use crate::utxo_store::UtxoStore;
use dugite_primitives::address::{Address, BaseAddress, EnterpriseAddress, PointerAddress};
use dugite_primitives::block::{Block, Point};
use dugite_primitives::credentials::{Credential, Pointer};
use dugite_primitives::network::NetworkId;
use dugite_primitives::transaction::*;
use dugite_primitives::value::Value;

const ERAS: [(Era, u64); 6] = [
    (Era::Shelley, 2),
    (Era::Allegra, 3),
    (Era::Mary, 4),
    (Era::Alonzo, 6),
    (Era::Babbage, 8),
    (Era::Conway, 9),
];

fn pool() -> Hash28 {
    Hash28::from_bytes([0x70; 28])
}

fn cred(byte: u8) -> Credential {
    Credential::VerificationKey(Hash28::from_bytes([byte; 28]))
}

fn output(address: Address, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// An output with stake for `cred(byte)`.
fn base(byte: u8, coin: u64) -> TransactionOutput {
    let address = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: cred(0xEE),
        stake: cred(byte),
    });
    output(address, coin)
}

fn pointer(slot: u64, coin: u64) -> TransactionOutput {
    let address = Address::Pointer(PointerAddress {
        network: NetworkId::Mainnet,
        payment: cred(0xEE),
        pointer: Pointer {
            slot,
            tx_index: 0,
            cert_index: 0,
        },
    });
    output(address, coin)
}

fn enterprise(coin: u64) -> TransactionOutput {
    let address = Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Mainnet,
        payment: cred(0xEE),
    });
    output(address, coin)
}

fn txin(tx: u8, index: u32) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tx; 32]),
        index,
    }
}

fn tx(id: u8, inputs: &[TransactionInput], outputs: Vec<TransactionOutput>) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([id; 32]));
    tx.is_valid = true;
    tx.body.inputs = inputs.to_vec();
    tx.body.outputs = outputs;
    tx.body.fee = Lovelace(1);
    tx
}

fn delegation(byte: u8) -> Certificate {
    Certificate::StakeDelegation {
        credential: cred(byte),
        pool_hash: pool(),
    }
}

/// A ledger, its window, and what is needed to make the next block.
struct Chain {
    ledger: LedgerState,
    seq: LedgerSeq,
    era: Era,
    major: u64,
    mode: BlockValidationMode,
}

impl Chain {
    /// Genesis outputs at `txin(0, _)`: two of A, one of B, one behind a pointer.
    fn new(era: Era, major: u64, store: Option<&Path>) -> Self {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = major;
        let mut ledger = LedgerState::new(params);
        ledger.epochs.ptr_stake_excluded = era >= Era::Conway;
        if let Some(path) = store {
            let store = UtxoStore::open_with_config(path, 16, 16, 10).unwrap();
            ledger.attach_utxo_store(store).unwrap();
        }
        let genesis = [
            base(A, 1_000),
            base(A, 2_000),
            base(B, 4_000),
            pointer(77, 8_000),
        ];
        for (i, output) in (0..).zip(genesis) {
            ledger.utxo.utxo_set.insert(txin(0, i), output);
        }
        ledger.rebuild_stake_distribution();
        Arc::make_mut(&mut ledger.certs.pool_params).insert(
            pool(),
            PoolRegistration {
                pool_id: pool(),
                vrf_keyhash: Hash32::ZERO,
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: vec![],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
        let seq = LedgerSeq::with_defaults(ledger.clone_without_utxos(), 100);
        Chain {
            ledger,
            seq,
            era,
            major,
            mode: BlockValidationMode::ApplyOnly,
        }
    }

    /// Apply a block of `txs` at `slot` on the tip and compare the stake. `id` is its hash,
    /// so two blocks of the same height can be told apart.
    fn block(&mut self, id: u8, slot: u64, txs: Vec<Transaction>) -> Point {
        let tip = &self.ledger.tip;
        let prev = tip.point.hash().copied().unwrap_or(Hash32::ZERO);
        let number = tip.block_number.0 + 1;
        let mut block: Block = make_test_block(slot, number, prev, txs);
        block.era = self.era;
        block.header.protocol_version.major = self.major;
        block.header.header_hash = Hash32::from_bytes([id; 32]);
        let delta = self
            .ledger
            .apply_block_with_delta(&block, self.mode)
            .unwrap_or_else(|e| panic!("{:?}: block {id:#x}: {e}", self.era));
        self.seq.push(delta);
        self.assert_no_drift(&format!("after block {id:#x}"));
        self.ledger.tip.point.clone()
    }

    fn roll_back(&mut self, to: &Point, blocks: usize) {
        let n = self.ledger.rollback_via_seq(&mut self.seq, to);
        assert_eq!(n, Some(blocks), "{:?}", self.era);
        self.assert_no_drift("after the rollback");
    }

    /// The window starts again at the present state, as after a bulk change.
    fn reanchor(&mut self) {
        self.seq = LedgerSeq::with_defaults(self.ledger.clone_without_utxos(), 100);
    }

    fn stake_of_all_outputs(&self) -> (HashMap<Hash32, Lovelace>, HashMap<Pointer, u64>) {
        let mut stake = StakeOfOutputs::new(&self.ledger);
        self.ledger
            .utxo
            .utxo_set
            .scan_all(|_, output| stake.add(output));
        (stake.credentials, stake.pointers)
    }

    fn assert_no_drift(&self, when: &str) {
        let (credentials, pointers) = self.stake_of_all_outputs();
        let kept = &self.ledger.certs.stake_distribution.stake_map;
        assert_eq!(*kept, credentials, "{:?}, {when}: stake_map", self.era);
        let kept = &self.ledger.epochs.ptr_stake;
        assert_eq!(*kept, pointers, "{:?}, {when}: ptr_stake", self.era);
        // An empty map would agree with an empty map.
        assert!(!credentials.is_empty(), "{:?}, {when}: control", self.era);
        let has_pointers = self.era < Era::Conway;
        assert_eq!(
            !pointers.is_empty(),
            has_pointers,
            "{:?}, {when}: control",
            self.era
        );
    }

    fn stake(&self, byte: u8) -> u64 {
        let map = &self.ledger.certs.stake_distribution.stake_map;
        map.get(&credential_to_hash(&cred(byte))).map_or(0, |l| l.0)
    }

    fn mark(&self, byte: u8) -> u64 {
        let mark = self.ledger.epochs.snapshots.mark.as_ref().expect("a mark");
        let stake = mark
            .stake_distribution
            .get(&credential_to_hash(&cred(byte)));
        stake.map_or(0, |l| l.0)
    }

    fn next_epoch(&self) -> u64 {
        (self.ledger.epoch.0 + 1) * self.ledger.epoch_length + 10
    }

    fn full_scans(&self) -> u64 {
        self.ledger.utxo.utxo_set.store().unwrap().full_scans()
    }
}

const A: u8 = 0xA1;
const B: u8 = 0xB2;
const C: u8 = 0xC3;

/// A registers and delegates; outputs of every kind of address appear, one with nothing in
/// it, and one of A's genesis outputs goes.
fn first_block() -> Vec<Transaction> {
    let outputs = vec![
        base(A, 300),
        base(C, 500),
        pointer(77, 90),
        pointer(78, 30),
        enterprise(70),
        base(C, 0),
    ];
    let mut tx = tx(1, &[txin(0, 0)], outputs);
    tx.body.certificates = vec![Certificate::StakeRegistration(cred(A)), delegation(A)];
    vec![tx]
}

/// A deregisters while it holds outputs. An output is made and spent within the block, and an
/// input is listed twice.
fn deregistering_block() -> Vec<Transaction> {
    let mut first = tx(
        2,
        &[txin(1, 0), txin(1, 0)],
        vec![base(B, 250), base(C, 50)],
    );
    first.body.certificates = vec![Certificate::StakeDeregistration(cred(A))];
    let second = tx(3, &[txin(2, 0), txin(1, 2)], vec![base(A, 340)]);
    vec![first, second]
}

/// A registers again, and from Alonzo on a script fails: the collateral is A's and B's, and
/// what is left of it goes behind a pointer.
fn registering_again_block(era: Era) -> Vec<Transaction> {
    let mut again = tx(4, &[txin(1, 4)], vec![base(A, 70)]);
    again.body.certificates = vec![Certificate::StakeRegistration(cred(A)), delegation(A)];
    let mut txs = vec![again];
    if era >= Era::Alonzo {
        let mut failed = tx(5, &[txin(0, 3)], vec![base(C, 7_999)]);
        failed.is_valid = false;
        failed.body.collateral = vec![txin(0, 1), txin(0, 2), txin(0, 1)];
        if era >= Era::Babbage {
            failed.body.collateral_return = Some(pointer(78, 5_000));
        }
        txs.push(failed);
    }
    txs
}

#[test]
fn the_stake_kept_by_the_blocks_is_that_of_all_outputs() {
    for (era, major) in ERAS {
        let mut c = Chain::new(era, major, None);
        c.assert_no_drift("at the start");
        let one = c.block(0x11, 100, first_block());
        assert_eq!(c.stake(A), 2_300, "{era:?}");
        c.block(0x12, 200, deregistering_block());
        assert_eq!(c.stake(A), 2_340, "{era:?}: deregistering keeps the stake");
        c.block(0x13, 300, registering_again_block(era));
        let at_the_tip = c.stake_of_all_outputs();

        // A fork switch: the same blocks come after another one.
        c.roll_back(&one, 2);
        assert_eq!(c.stake(A), 2_300, "{era:?}");
        c.block(0x22, 150, vec![]);
        c.block(0x23, 200, deregistering_block());
        let before = c.block(0x24, 300, registering_again_block(era));
        assert!(c.stake_of_all_outputs() == at_the_tip, "{era:?}");

        // The boundary, back over it, and over it again.
        let slot = c.next_epoch();
        c.block(0x25, slot, vec![tx(6, &[txin(2, 1)], vec![base(A, 50)])]);
        let expected = c.stake(A) - 50;
        assert_ne!(expected, 0, "control");
        assert_eq!(c.mark(A), expected, "{era:?}: A counts again");
        assert_eq!(c.mark(B), 0, "{era:?}: B delegates to nobody");
        c.roll_back(&before, 1);
        c.block(0x26, slot + 1, vec![]);
        assert_eq!(c.mark(A), expected, "{era:?}");
        let slot = c.next_epoch();
        c.block(0x27, slot, vec![tx(7, &[txin(4, 0)], vec![base(B, 69)])]);
    }
}

/// The hard fork to Conway drops the stake behind pointers, and a rollback over it brings that
/// back.
#[test]
fn the_fork_to_conway_and_back_keeps_the_stake_of_all_outputs() {
    let mut c = Chain::new(Era::Babbage, 9, None);
    c.block(0x11, 100, first_block());
    let before = c.block(0x12, 200, deregistering_block());
    let in_babbage = c.stake_of_all_outputs();
    let triggers = [(Era::Conway, 1)].into_iter().collect();
    c.ledger.set_hard_fork_triggers(triggers);

    let slot = c.next_epoch();
    c.era = Era::Conway;
    let at_the_fork = c.block(0x13, slot, registering_again_block(Era::Conway));
    let in_conway = c.stake_of_all_outputs();
    let spending = || vec![tx(6, &[txin(1, 3), txin(4, 0)], vec![pointer(78, 99)])];
    c.block(0x14, slot + 1, spending());
    assert_eq!(c.ledger.era, Era::Conway, "control");
    assert!(c.stake_of_all_outputs() != in_conway, "control");

    // Back to the fork's own block: its state is made from the window's anchor, in Babbage,
    // and the deltas from there over the fork.
    c.roll_back(&at_the_fork, 1);
    assert_eq!(c.ledger.era, Era::Conway);
    assert!(c.ledger.epochs.ptr_stake_excluded);
    assert!(c.stake_of_all_outputs() == in_conway);
    c.block(0x24, slot + 1, spending());

    c.era = Era::Babbage;
    c.roll_back(&before, 2);
    assert_eq!(c.ledger.era, Era::Babbage, "control");
    assert!(c.stake_of_all_outputs() == in_babbage);
    c.era = Era::Conway;
    c.block(0x33, slot + 2, registering_again_block(Era::Conway));
}

/// A block's transaction that spends what the transaction `spent` made. What A or B had goes to
/// the other one, one credential loses all it had, a new one gets its first output, the same for
/// a pointer, and C gets some more.
fn moving(spent: u8, id: u8) -> Vec<Transaction> {
    let inputs: Vec<_> = (0..3).map(|index| txin(spent, index)).collect();
    let coin = u64::from(id);
    let outputs = vec![
        base(if id.is_multiple_of(2) { A } else { B }, 1_000 + coin),
        base(id, 2_000 + coin),
        pointer(100 + coin, 3_000 + coin),
        base(C, 4_000 + coin),
    ];
    vec![tx(id, &inputs, outputs)]
}

/// Rollbacks of one block up to all k of a full window, whose anchor has moved on with the
/// chain: the stake goes back with the outputs, and the other branch goes on from there.
#[test]
fn a_rollback_of_up_to_k_blocks_takes_the_stake_back_with_the_outputs() {
    const K: u8 = 6;
    const TIP: u8 = 10;
    /// The first block of the second epoch.
    const BOUNDARY: u8 = 8;
    /// Added to a block's number for its counterpart on the other branch.
    const OTHER: u8 = 0x80;

    // With checkpoints in the window, and without any.
    for ((era, major), interval) in ERAS.into_iter().flat_map(|era| [(era, 2), (era, 100)]) {
        // Within the second epoch, back over its first block, and all of the window.
        for depth in [1, 2, 3, K] {
            let case = format!("{era:?}, {depth} blocks, checkpoints every {interval}");
            let mut c = Chain::new(era, major, None);
            // No Byron epochs, so that the next epoch is the first one after this.
            c.ledger.shelley_transition_epoch = 0;
            let epoch_length = c.ledger.epoch_length;
            c.ledger.set_epoch_length(epoch_length, u64::from(K));
            let anchor = c.ledger.clone_without_utxos();
            c.seq = LedgerSeq::new(anchor, u64::from(K), interval);
            let slot = |number: u8| {
                let epoch = if number < BOUNDARY { 0 } else { epoch_length };
                epoch + u64::from(number) * 100
            };

            let mut chain = vec![(c.ledger.tip.point.clone(), c.stake_of_all_outputs())];
            for number in 1..=TIP {
                let point = c.block(number, slot(number), moving(number - 1, number));
                chain.push((point, c.stake_of_all_outputs()));
            }
            assert_eq!(c.ledger.epoch.0, 1, "{case}: control: over the boundary");
            assert_eq!(c.seq.max_rollback(), usize::from(K), "{case}: control");
            assert_eq!(c.ledger.utxo.diff_seq.len(), usize::from(K), "{case}");
            assert_ne!(*c.seq.anchor_point(), chain[0].0, "{case}: control");

            // `block` and `roll_back` compare the stake too. This one is the comparison that
            // a start makes, and gives how many credentials were in it.
            let compared = |c: &Chain| {
                let mut stake = StakeOfOutputs::new(&c.ledger);
                let outputs = &c.ledger.utxo.utxo_set;
                outputs.scan_all(|_, output| stake.add(output));
                let difference = stake.difference_from(&c.ledger);
                assert!(difference.is_none(), "{case}: {difference:?}");
                stake.credential_count()
            };

            let fork = TIP - depth;
            let (point, before) = &chain[usize::from(fork)];
            assert!(c.stake_of_all_outputs() != *before, "{case}: control");
            c.roll_back(point, usize::from(depth));
            assert!(c.stake_of_all_outputs() == *before, "{case}: as before");
            // A or B, C, and the credential of the fork's own block.
            assert_eq!(compared(&c), 3, "{case}");
            assert_eq!(c.stake(fork), 2_000 + u64::from(fork), "{case}: again");
            assert_eq!(c.stake(TIP), 0, "{case}: rolled back");
            let epoch = u64::from(fork >= BOUNDARY);
            assert_eq!(c.ledger.epoch.0, epoch, "{case}");

            // The other branch, one block longer.
            let mut spent = fork;
            for number in fork + 1..=TIP + 1 {
                let id = OTHER + number;
                c.block(id, slot(number) + 50, moving(spent, id));
                spent = id;
            }
            assert_eq!(compared(&c), 3, "{case}: the other branch");
            assert_eq!(c.stake(spent), 2_000 + u64::from(spent), "{case}");
            assert_eq!(c.stake(fork), 0, "{case}: spent on the other branch");
            assert_eq!(c.ledger.epoch.0, 1, "{case}: over the boundary");
        }
    }
}

/// The blocks of a node at the tip are validated in full, on another path through the rules.
#[test]
fn validated_blocks_keep_the_stake_of_all_outputs() {
    let key = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x5A; 32]).unwrap();
    let owner = Credential::VerificationKey(key.verification_key().hash());
    let own = |coin| {
        let address = Address::Base(BaseAddress {
            network: NetworkId::Mainnet,
            payment: owner.clone(),
            stake: owner.clone(),
        });
        output(address, coin)
    };
    let sign = |mut tx: Transaction, fee| {
        tx.body.fee = Lovelace(fee);
        tx.witness_set.vkey_witnesses.push(VKeyWitness {
            vkey: key.verification_key().to_bytes().to_vec(),
            signature: key.sign(tx.hash.as_bytes()),
        });
        tx
    };
    let mut c = Chain::new(Era::Conway, 9, None);
    c.ledger.utxo.utxo_set.insert(txin(0, 9), own(10_000_000));
    c.ledger.rebuild_stake_distribution();
    c.reanchor();
    c.mode = BlockValidationMode::ValidateAll;
    let held = |c: &Chain| {
        let map = &c.ledger.certs.stake_distribution.stake_map;
        map.get(&credential_to_hash(&owner)).map_or(0, |l| l.0)
    };
    assert_eq!(held(&c), 10_000_000, "control");

    let deposit = c.ledger.epochs.protocol_params.key_deposit;
    let mut first = tx(
        1,
        &[txin(0, 9)],
        vec![own(3_000_000), base(C, 6_800_000 - deposit.0)],
    );
    first.body.certificates = vec![
        Certificate::ConwayStakeRegistration {
            credential: owner.clone(),
            deposit,
        },
        Certificate::StakeDelegation {
            credential: owner.clone(),
            pool_hash: pool(),
        },
    ];
    let one = c.block(0x11, 1_000, vec![sign(first, 200_000)]);
    assert_eq!(held(&c), 3_000_000);
    assert_eq!(c.stake(C), 6_800_000 - deposit.0);

    let second = || {
        let tx = tx(2, &[txin(1, 0)], vec![own(1_500_000), base(C, 1_300_000)]);
        vec![sign(tx, 200_000)]
    };
    c.block(0x12, 1_100, second());
    assert_eq!(held(&c), 1_500_000);
    c.roll_back(&one, 1);
    assert_eq!(held(&c), 3_000_000);
    c.block(0x22, 1_200, second());

    // Not a mode that takes anything: the same input again.
    let mut again = make_test_block(1_300, 3, *c.ledger.tip.point.hash().unwrap(), second());
    again.era = Era::Conway;
    again.header.protocol_version.major = 9;
    let refused = c.ledger.apply_block(&again, c.mode);
    assert!(refused.is_err(), "control: validated");
}

/// Byron outputs have no stake. The first of it comes with the outputs of the hard fork's own
/// block, and the first Shelley boundary after that counts it.
#[test]
fn the_first_stake_after_byron_is_that_of_all_outputs() {
    let mut c = Chain::new(Era::Shelley, 2, None);
    let byron = |coin| {
        let payload = vec![0; 32];
        let address = Address::Byron(dugite_primitives::address::ByronAddress { payload });
        output(address, coin)
    };
    c.ledger.era = Era::Byron;
    c.ledger.shelley_transition_epoch = 0;
    c.ledger.utxo.utxo_set = crate::utxo::UtxoSet::new();
    // The hard fork drops the one with nothing in it.
    for (i, coin) in [(0, 1_000), (1, 0), (2, 7)] {
        c.ledger.utxo.utxo_set.insert(txin(0, i), byron(coin));
    }
    c.ledger.rebuild_stake_distribution();
    let nothing = (HashMap::new(), HashMap::new());
    assert!(c.stake_of_all_outputs() == nothing, "control");
    c.reanchor();

    let slot = c.next_epoch();
    let forked = c.block(0x11, slot, first_block());
    assert_eq!(c.ledger.era, Era::Shelley, "control");
    assert_eq!(c.stake(A), 300);
    c.block(0x12, slot + 1, deregistering_block());
    let before = c.block(0x13, slot + 2, registering_again_block(Era::Shelley));
    let expected = c.stake(A);
    let boundary = c.next_epoch();
    c.block(0x14, boundary, vec![]);
    assert_eq!(c.mark(A), expected);
    c.roll_back(&before, 1);
    c.block(0x24, boundary + 1, vec![]);
    assert_eq!(c.mark(A), expected);

    // Back to the fork's block, and over it.
    c.roll_back(&forked, 3);
    let n = c.ledger.rollback_via_seq(&mut c.seq, &Point::Origin);
    assert_eq!(n, Some(1));
    assert_eq!(c.ledger.era, Era::Byron, "control");
    assert!(c.ledger.certs.stake_distribution.stake_map.is_empty());
    assert!(c.ledger.epochs.ptr_stake.is_empty());
    assert_eq!(c.ledger.utxo.utxo_set.len(), 3);
}

/// A rollback below the window, or a fork switch that needs one, takes a stored snapshot while
/// the node runs. Its stake is the stored one: nothing adds it up again.
#[test]
fn a_snapshot_adopted_while_running_has_the_stake_of_its_outputs() {
    for (era, major) in ERAS {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Chain::new(era, major, Some(&dir.path().join("store")));
        c.block(0x11, 100, first_block());
        let saved = c.block(0x12, 200, deregistering_block());
        let file = dir.path().join("ledger.bin");
        c.ledger.save_utxo_snapshot().unwrap();
        c.ledger.save_snapshot(&file).unwrap();

        c.block(0x13, 300, registering_again_block(era));
        let slot = c.next_epoch();
        c.block(0x14, slot, vec![tx(6, &[txin(2, 1)], vec![base(A, 50)])]);
        let left = c.stake_of_all_outputs();

        let snapshot = LedgerState::load_snapshot(&file).unwrap();
        assert!(c.ledger.adopt_snapshot_with_utxo_store(snapshot).unwrap());
        assert_eq!(c.ledger.tip.point, saved);
        assert!(c.stake_of_all_outputs() != left, "control: another set");
        c.assert_no_drift("after the snapshot was adopted");
        c.reanchor();

        // The other fork, over a boundary and back within the new window.
        let again = c.block(0x23, 250, registering_again_block(era));
        let slot = c.next_epoch();
        c.block(0x24, slot, vec![tx(6, &[txin(2, 1)], vec![base(A, 50)])]);
        c.roll_back(&again, 1);
        c.block(0x25, slot, vec![]);
        assert_eq!(c.mark(A), c.stake(A), "{era:?}");
    }
}

/// What a start does with a stored snapshot, in one pass over the store. The boundary after it
/// reads no entry.
#[test]
fn the_first_boundary_after_a_restart_does_not_read_the_utxo_set() {
    for (era, major) in ERAS {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Chain::new(era, major, Some(&dir.path().join("store")));
        // No Byron epochs, so that the next epoch is the first one after this.
        c.ledger.shelley_transition_epoch = 0;
        c.block(0x11, 100, first_block());
        c.block(0x12, 200, deregistering_block());
        c.ledger.save_utxo_snapshot().unwrap();
        c.ledger
            .save_snapshot(&dir.path().join("ledger.bin"))
            .unwrap();
        let expected = c.stake_of_all_outputs();

        let mut store = c.ledger.utxo.utxo_set.detach_store().unwrap();
        let mut ledger = LedgerState::load_snapshot(&dir.path().join("ledger.bin")).unwrap();
        // Of the configuration, not in the file.
        ledger.security_param = c.ledger.security_param;
        assert!(ledger.restore_utxo_store_before_attach(&mut store).unwrap());
        let before = store.full_scans();
        ledger.attach_utxo_store_and_rebuild_stake(store).unwrap();
        c.ledger = ledger;
        assert_eq!(c.full_scans() - before, 1, "{era:?}: one pass");
        assert!(c.stake_of_all_outputs() == expected, "{era:?}");
        c.assert_no_drift("after the start");
        c.reanchor();

        c.ledger.recompute_snapshot_pool_stakes();
        // Applied without the comparison, which reads the set itself.
        let slot = c.next_epoch();
        let tip = *c.ledger.tip.point.hash().unwrap();
        let mut block = make_test_block(slot, 3, tip, registering_again_block(era));
        block.era = era;
        block.header.protocol_version.major = major;
        let before = c.full_scans();
        c.ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert_eq!(c.ledger.epoch.0, 1, "{era:?}: control: a boundary");
        assert_eq!(c.full_scans(), before, "{era:?}: no pass at the boundary");
        c.assert_no_drift("after the boundary");
        c.ledger.rebuild_stake_distribution();
        assert!(c.full_scans() > before, "control: a rebuild is counted");
    }
}

/// Start from `file` and `store` as the node does, and give what it logs.
fn start(file: &Path, mut store: UtxoStore) -> (Result<LedgerState, LedgerError>, String) {
    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    crate::test_log::keep_callsites_live();
    let ledger = tracing::subscriber::with_default(subscriber, || -> Result<_, LedgerError> {
        let mut ledger = LedgerState::load_snapshot(file).unwrap();
        ledger.restore_utxo_store_before_attach(&mut store).unwrap();
        ledger.attach_utxo_store_and_rebuild_stake(store)?;
        Ok(ledger)
    });
    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    (ledger, log)
}

const EQUAL: &str = "with that of its UTxO set: no difference";
const NOT_COMPARED: &str = "was not compared with that of its UTxO set: ";

/// The one of the two outcomes of a start that goes on that `log` has.
fn outcome(log: &str) -> &'static str {
    let found: Vec<_> = [EQUAL, NOT_COMPARED]
        .into_iter()
        .filter(|text| log.contains(text))
        .collect();
    assert_eq!(found.len(), 1, "{log}");
    found[0]
}

/// Two blocks, `edit` on the ledger, a save, and a start from it. The files are in `dir`.
fn start_after(
    dir: &Path,
    era: Era,
    major: u64,
    edit: impl FnOnce(&mut LedgerState),
) -> (Chain, Result<LedgerState, LedgerError>, String) {
    let file = dir.join("ledger.bin");
    let mut c = Chain::new(era, major, Some(&dir.join("store")));
    c.block(0x11, 100, first_block());
    c.block(0x12, 200, deregistering_block());
    edit(&mut c.ledger);
    c.ledger.save_utxo_snapshot().unwrap();
    c.ledger.save_snapshot(&file).unwrap();
    // As a crash leaves it: the store is ahead of the ledger snapshot.
    c.ledger.utxo.utxo_set.insert(txin(9, 9), base(B, 5));
    let store = c.ledger.utxo.utxo_set.detach_store().unwrap();
    let (ledger, log) = start(&file, store);
    (c, ledger, log)
}

/// The start of [`start_after`] ends, and this is how the two differ.
fn difference_after(era: Era, major: u64, edit: impl FnOnce(&mut LedgerState)) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (_, ledger, log) = start_after(dir.path(), era, major, edit);
    for text in [EQUAL, NOT_COMPARED] {
        assert!(!log.contains(text), "{era:?}: {log}");
    }
    match ledger {
        Err(LedgerError::OtherStakeThanOutputs(difference)) => difference,
        Err(e) => panic!("{era:?}: another error: {e}"),
        Ok(_) => panic!("{era:?}: the start goes on"),
    }
}

#[test]
fn a_start_ends_at_a_stored_stake_that_is_not_that_of_the_outputs() {
    let d = credential_to_hash(&cred(0xD4));
    let difference = difference_after(Era::Babbage, 8, |ledger| {
        let stake = &mut ledger.certs.stake_distribution.stake_map;
        stake.insert(credential_to_hash(&cred(A)), Lovelace(2_345));
        assert_eq!(
            stake.remove(&credential_to_hash(&cred(C))),
            Some(Lovelace(550))
        );
        stake.insert(d, Lovelace(7));
        // An entry with nothing in it is no difference.
        stake.insert(credential_to_hash(&cred(0xE5)), Lovelace(0));
        *ledger.epochs.ptr_stake.values_mut().min().unwrap() += 1;
    });
    let hex = |byte| credential_to_hash(&cred(byte)).to_hex();
    // Only three examples.
    let expected = format!(
        "3 credentials and 1 pointers differ, by 563 lovelace in all; the largest: \
         credential {}: held 0, outputs 550; credential {}: held 7, outputs 0; \
         credential {}: held 2345, outputs 2340",
        hex(C),
        d.to_hex(),
        hex(A)
    );
    assert_eq!(difference, expected);
}

/// One lovelace in one entry is enough.
#[test]
fn a_start_ends_at_one_credential_or_one_pointer() {
    for (era, major) in ERAS {
        let difference = difference_after(era, major, |ledger| {
            let stake = &mut ledger.certs.stake_distribution.stake_map;
            stake.get_mut(&credential_to_hash(&cred(A))).unwrap().0 += 1;
        });
        let start = "1 credentials and 0 pointers differ, by 1 lovelace in all; ";
        assert!(difference.starts_with(start), "{era:?}: {difference}");

        let difference = difference_after(era, major, |ledger| {
            // From Conway on there must be none at all.
            let pointer = Pointer {
                slot: 77,
                tx_index: 0,
                cert_index: 0,
            };
            assert_eq!(ledger.epochs.ptr_stake.is_empty(), era >= Era::Conway);
            *ledger.epochs.ptr_stake.entry(pointer).or_insert(0) += 1;
        });
        let start = "0 credentials and 1 pointers differ, by 1 lovelace in all; ";
        assert!(difference.starts_with(start), "{era:?}: {difference}");
    }
}

/// Without outputs there is nothing to compare with, and the start goes on with what it has.
#[test]
fn a_start_without_outputs_compares_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ledger.bin");
    let mut saved = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let a = credential_to_hash(&cred(A));
    let stake = &mut saved.certs.stake_distribution.stake_map;
    stake.insert(a, Lovelace(1_000));
    saved.save_snapshot(&file).unwrap();

    let store = UtxoStore::open_with_config(dir.path().join("store"), 16, 16, 10).unwrap();
    let (ledger, log) = start(&file, store);
    assert_eq!(outcome(&log), NOT_COMPARED);
    let ledger = ledger.unwrap();
    let kept = &ledger.certs.stake_distribution.stake_map;
    assert_eq!(kept.get(&a), Some(&Lovelace(1_000)));
}

/// What such a start saves is compared again by the next one.
#[test]
fn a_start_finds_the_stored_stake_equal_in_every_era() {
    for (era, major) in ERAS {
        let dir = tempfile::tempdir().unwrap();
        let (mut c, ledger, log) = start_after(dir.path(), era, major, |_| {});
        c.ledger = ledger.unwrap();
        c.assert_no_drift("after the start");
        assert_eq!(outcome(&log), EQUAL, "{era:?}");
        let line = log.lines().find(|line| line.contains(EQUAL)).unwrap();
        assert!(line.contains("credentials=3 "), "{line}");
        let pointers = if era < Era::Conway { 2 } else { 0 };
        assert!(line.contains(&format!("pointers={pointers}")), "{line}");

        let file = dir.path().join("ledger.bin");
        c.ledger.utxo.utxo_set.set_store_paired(true);
        c.ledger.save_utxo_snapshot().unwrap();
        c.ledger.save_snapshot(&file).unwrap();
        let store = c.ledger.utxo.utxo_set.detach_store().unwrap();
        let (ledger, log) = start(&file, store);
        assert!(ledger.is_ok(), "{era:?}: again");
        assert_eq!(outcome(&log), EQUAL, "{era:?}: again");
    }
}

/// A state converted from cardano-node's brings its outputs along, and loading it adds up their
/// stake: what cardano-node had in its place is not compared.
#[test]
fn a_start_from_a_converted_state_reports_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ledger.bin");
    let mut converted =
        LedgerState::try_from_haskell_snapshot(&base_hs(), NetworkId::Testnet).unwrap();
    converted.utxo.utxo_set.insert(txin(0, 0), base(A, 1_000));
    let stake = &mut converted.certs.stake_distribution.stake_map;
    stake.insert(credential_to_hash(&cred(A)), Lovelace(999));
    converted.save_snapshot(&file).unwrap();

    let store = UtxoStore::open_with_config(dir.path().join("store"), 16, 16, 10).unwrap();
    let (ledger, log) = start(&file, store);
    assert_eq!(outcome(&log), EQUAL);
    let ledger = ledger.unwrap();
    let kept = &ledger.certs.stake_distribution.stake_map;
    assert_eq!(
        kept.get(&credential_to_hash(&cred(A))),
        Some(&Lovelace(1_000))
    );
}

/// A snapshot of another format is refused, so its stake is never compared.
#[test]
fn a_snapshot_of_an_older_format_does_not_get_to_the_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ledger.bin");
    let c = Chain::new(Era::Conway, 9, None);
    c.ledger.save_snapshot(&file).unwrap();
    assert!(LedgerState::load_snapshot(&file).is_ok(), "control");
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[4] -= 1;
    std::fs::write(&file, bytes).unwrap();
    assert!(LedgerState::load_snapshot(&file).is_err());
}
