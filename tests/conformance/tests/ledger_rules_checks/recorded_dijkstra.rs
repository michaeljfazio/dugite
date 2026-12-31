//! The replay of the LEDGER and NEWEPOCH vectors, on Dijkstra vectors made from what a
//! cardano-node 12.0.1 recorded: its ledger states around three endorser blocks and the
//! transactions between them (`crates/dugite-node/tests/fixtures/cardano-node-12.0.1-leios`).
//!
//! A state in the node's file has its UTxO in another file; a vector has it inline, so it is put
//! back. The node has no state after every transaction. What one of these transactions does (one
//! input, one output to a key, a fee, nothing else) is taken from the UTXO rule by hand, and after
//! all transactions the result has to be the next state that the node recorded.
//!
//! Needs no corpus.

use std::collections::BTreeMap;

use dugite_conformance::upstream::ledger_rules_replay::apply::list_members;
use dugite_conformance::upstream::ledger_rules_replay::replay::{
    compare_reasons, replay_vector, replay_vector_with, Verdict,
};
use dugite_conformance::upstream::ledger_rules_replay::vector::{decode_vector, era_of, ImpVector};
use dugite_ledger::state::RegisteredBlsKey;
use dugite_ledger::LedgerState;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;

macro_rules! node {
    ($file:expr) => {
        include_bytes!(concat!(
            "../../../../crates/dugite-node/tests/fixtures/cardano-node-12.0.1-leios/",
            $file
        ))
        .as_slice()
    };
}
macro_rules! snapshot {
    ($slot:literal) => {
        (
            node!(concat!($slot, "/state")),
            node!(concat!($slot, "/tables")),
        )
    };
}
macro_rules! endorsed {
    ($slot:literal) => {
        include_bytes!(concat!(
            "../../../../crates/dugite-serialization/tests/fixtures/leios/",
            $slot,
            ".txs"
        ))
        .as_slice()
    };
}

type Item = Vec<u8>;

fn members(cbor: &[u8]) -> Vec<Item> {
    list_members(cbor).unwrap()
}

/// `n` as a CBOR head of `major`.
fn head(major: u8, n: u64) -> Item {
    let mut out = Vec::new();
    minicbor::Encoder::new(&mut out).u64(n).unwrap();
    out[0] |= major << 5;
    out
}

fn list(items: &[Item]) -> Item {
    [head(4, items.len() as u64), items.concat()].concat()
}

fn number(cbor: &[u8]) -> u64 {
    minicbor::Decoder::new(cbor).u64().unwrap()
}

/// The CBOR items in `bytes`, which has nothing else.
fn sequence(bytes: &[u8]) -> Vec<Item> {
    let mut d = minicbor::Decoder::new(bytes);
    let mut items = Vec::new();
    while d.position() < bytes.len() {
        let start = d.position();
        d.skip().unwrap();
        items.push(bytes[start..d.position()].to_vec());
    }
    items
}

/// A `NewEpochState` of cardano-node, taken apart as far as a transaction changes it.
#[derive(Clone)]
struct State {
    nes: Vec<Item>,
    epoch_state: Vec<Item>,
    ledger: Vec<Item>,
    utxo_state: Vec<Item>,
    /// `TxIn` to `TxOut`, both as `MemPack` packs them.
    utxo: BTreeMap<Item, Item>,
}

impl State {
    fn read((state, tables): (&[u8], &[u8])) -> Self {
        // `[version, [[era, ..], ..]]`; Dijkstra is the eighth and current era, `[start, [version,
        // [tip, NewEpochState, ..]]]` in the first case and `[start, [tip, ..]]` in the other.
        let eras = members(&members(&members(state)[1])[0]);
        let current = members(&members(&eras[7])[1]);
        let nes = current
            .iter()
            .find(|item| matches!(list_members(item), Ok(fields) if fields.len() == 7))
            .map(|item| members(item))
            .unwrap();
        let epoch_state = members(&nes[4]);
        let ledger = members(&epoch_state[1]);
        let utxo_state = members(&ledger[1]);

        let tables = &members(tables)[0];
        let mut d = minicbor::Decoder::new(tables);
        let mut utxo = BTreeMap::new();
        for _ in 0..d.map().unwrap().unwrap() {
            let input = d.bytes().unwrap().to_vec();
            // The index is written in another order there; 0 is the same in both.
            assert_eq!(input[32..], [0, 0]);
            utxo.insert(input, d.bytes().unwrap().to_vec());
        }
        assert_eq!(d.position(), tables.len());
        State {
            nes,
            epoch_state,
            ledger,
            utxo_state,
            utxo,
        }
    }

    fn ledger_state(&self) -> Item {
        let bytes = |b: &Item| [head(2, b.len() as u64), b.clone()].concat();
        let mut utxo = head(5, self.utxo.len() as u64);
        for (input, output) in &self.utxo {
            utxo.extend(bytes(input));
            utxo.extend(bytes(output));
        }
        let mut utxo_state = self.utxo_state.clone();
        utxo_state[0] = utxo;
        let mut ledger = self.ledger.clone();
        ledger[1] = list(&utxo_state);
        list(&ledger)
    }

    fn new_epoch_state(&self) -> Item {
        let mut epoch_state = self.epoch_state.clone();
        epoch_state[1] = self.ledger_state();
        let mut nes = self.nes.clone();
        nes[4] = list(&epoch_state);
        list(&nes)
    }

    fn fees(&self) -> u64 {
        number(&self.utxo_state[2])
    }

    fn epoch(&self) -> u64 {
        number(&self.nes[1])
    }

    /// `LedgerEnv`: slot, epoch, index, parameters (`cgsCurPParams`), treasury and reserves.
    fn environment(&self, slot: u64) -> Item {
        let gov = members(&self.utxo_state[3]);
        list(&[
            head(0, slot),
            list(&[head(0, self.epoch())]),
            head(0, 0),
            gov[3].clone(),
            self.epoch_state[0].clone(),
        ])
    }

    /// The state after one of the recorded transactions.
    fn after(&self, tx: &Payment) -> State {
        let mut next = self.clone();
        next.utxo.remove(&tx.input).unwrap();
        next.utxo.insert(
            [&tx.id[..], &[0, 0]].concat(),
            // `TxOutCompact`, an address with its length, `CompactValueAdaOnly`, the coin.
            [&[0, 29], &tx.address[..], &[0], &var_len(tx.coin)].concat(),
        );
        next.utxo_state[2] = head(0, self.fees() + tx.fee);
        next
    }
}

/// `VarLen` of `mempack`: groups of seven bits, the highest first, all but the last marked.
fn var_len(mut n: u64) -> Item {
    let mut out = vec![(n & 0x7f) as u8];
    while n > 0x7f {
        n >>= 7;
        out.insert(0, (n & 0x7f) as u8 | 0x80);
    }
    out
}

/// A transaction with one input and one output.
struct Payment {
    cbor: Item,
    id: [u8; 32],
    input: Item,
    address: Item,
    coin: u64,
    fee: u64,
}

fn payment(cbor: Item) -> Payment {
    let tx = dugite_serialization::decode::rules::dijkstra_transaction_in_block(&cbor).unwrap();
    let ([input], [output]) = (&tx.body.inputs[..], &tx.body.outputs[..]) else {
        panic!("not a payment");
    };
    assert_eq!(input.index, 0);
    let address = output.address.to_bytes();
    assert_eq!(address.len(), 29);
    Payment {
        id: *tx.hash.as_bytes(),
        input: [&input.transaction_id.as_bytes()[..], &[0, 0]].concat(),
        address,
        coin: output.value.coin.0,
        fee: tx.body.fee.0,
        cbor,
    }
}

/// The transactions in the blocks at `slots`, with their slots.
fn in_blocks(slots: &[u64]) -> Vec<(u64, Payment)> {
    let mut all = Vec::new();
    for block in sequence(node!("blocks-34-1206.cbor")) {
        let block = members(&members(&block)[1]);
        let slot = number(&members(&members(&block[0])[0])[1]);
        if slots.contains(&slot) {
            let txs = members(&members(&block[1])[0]);
            assert!(!txs.is_empty());
            all.extend(txs.into_iter().map(|tx| (slot, payment(tx))));
        }
    }
    all
}

fn ledger_vector(before: &State, slot: u64, tx: &Payment) -> ImpVector {
    ImpVector {
        rule: "LEDGER".into(),
        era: Era::Dijkstra,
        ctx_cbor: vec![0xf6],
        env_cbor: before.environment(slot),
        st_cbor: before.ledger_state(),
        sig_cbor: tx.cbor.clone(),
        st_out_cbor: None,
        failures_cbor: None,
    }
}

fn verdict(vector: &ImpVector) -> Verdict {
    replay_vector(vector).expect("a replayed rule").verdict
}

fn diverges(vector: &ImpVector, how: &str) {
    match verdict(vector) {
        Verdict::Diverges(what) if what.starts_with(how) => {}
        other => panic!("expected {how}, got {other:?}"),
    }
}

/// Every transaction of the chain, one LEDGER vector each, from one recorded state to the next.
#[test]
fn every_recorded_dijkstra_transaction_gives_the_recorded_state() {
    let mut state = State::read(snapshot!("31"));
    let mut applied = 0;
    for (blocks, endorsed, recorded) in [
        (&[34, 40][..], (51, endorsed!("40")), snapshot!("51")),
        (&[56, 60, 64][..], (71, endorsed!("64")), snapshot!("71")),
        (&[][..], (88, endorsed!("71")), snapshot!("88")),
    ] {
        let mut txs = in_blocks(blocks);
        let (slot, endorsed) = endorsed;
        txs.extend(sequence(endorsed).into_iter().map(|tx| (slot, payment(tx))));
        for (slot, tx) in &txs {
            let after = state.after(tx);
            let mut vector = ledger_vector(&state, *slot, tx);
            vector.st_out_cbor = Some(after.ledger_state());
            assert_eq!(verdict(&vector), Verdict::Match, "slot {slot}");
            state = after;
            applied += 1;
        }
        let recorded = State::read(recorded);
        assert_eq!(state.utxo, recorded.utxo);
        assert_eq!(state.fees(), recorded.fees());
        assert_eq!(state.ledger[0], recorded.ledger[0], "CertState");
        state = recorded;
    }
    assert_eq!(state.fees(), applied * 20_000);
}

/// A state that is one lovelace off, or that of another transaction, is no match.
#[test]
fn a_wrong_dijkstra_state_after_a_transaction_is_found() {
    let state = State::read(snapshot!("31"));
    let (slot, tx) = in_blocks(&[34]).remove(0);
    let mut vector = ledger_vector(&state, slot, &tx);

    let mut after = state.after(&tx);
    after.utxo_state[2] = head(0, after.fees() + 1);
    vector.st_out_cbor = Some(after.ledger_state());
    diverges(&vector, "STATE_MISMATCH");

    let mut richer = payment(tx.cbor.clone());
    richer.coin += 1;
    vector.st_out_cbor = Some(state.after(&richer).ledger_state());
    diverges(&vector, "STATE_MISMATCH");

    vector.st_out_cbor = Some(state.ledger_state());
    diverges(&vector, "STATE_MISMATCH");
}

fn no_new_epoch(state: &State) -> ImpVector {
    ImpVector {
        rule: "NEWEPOCH".into(),
        era: Era::Dijkstra,
        ctx_cbor: vec![0xf6],
        env_cbor: vec![0xf6],
        st_cbor: state.new_epoch_state(),
        sig_cbor: head(0, state.epoch()),
        st_out_cbor: Some(state.new_epoch_state()),
        failures_cbor: None,
    }
}

/// NEWEPOCH does nothing when the epoch is not the next one (`Conway/Rules/NewEpoch.hs`, `if eNo /=
/// succ eL then pure src`): the whole of a recorded state goes in and has to come out.
#[test]
fn recorded_dijkstra_states_survive_an_epoch_that_is_not_new() {
    let all = [
        snapshot!("31"),
        snapshot!("51"),
        snapshot!("71"),
        snapshot!("88"),
        snapshot!("618"),
        snapshot!("1206"),
    ]
    .map(State::read);
    for (i, state) in all.iter().enumerate() {
        let mut vector = no_new_epoch(state);
        assert_eq!(verdict(&vector), Verdict::Match, "state {i}");
        let other = &all[(i + 1) % all.len()];
        vector.st_out_cbor = Some(other.new_epoch_state());
        diverges(&vector, "STATE_MISMATCH");
    }
}

/// What the state has from Dijkstra on is compared: change it in dugite's, and it is named.
#[test]
fn the_leios_parts_of_a_state_are_compared() {
    type Change = fn(&mut LedgerState);
    let changes: [(&str, Change); 5] = [
        ("pstate:bls", |st| {
            st.certs.bls_key_hashes.insert(Hash32::from_bytes([7; 32]));
        }),
        ("pstate:poolbls", |st| {
            let pools = std::sync::Arc::make_mut(&mut st.certs.pool_params);
            let key = pools.values_mut().find_map(|pool| pool.bls_key.as_mut());
            let Some(RegisteredBlsKey::Active { registered_in, .. }) = key else {
                panic!("no pool has a key");
            };
            registered_in.0 += 1;
        }),
        ("snapshots:mark/leios", |st| {
            st.epochs.snapshots.mark.as_mut().unwrap().leios_max_key_age += 1;
        }),
        ("snapshots:set/leios", |st| {
            st.epochs
                .snapshots
                .set
                .as_mut()
                .unwrap()
                .leios_committee_size -= 1;
        }),
        ("snapshots:set/poolbls", |st| {
            let set = st.epochs.snapshots.set.as_mut().unwrap();
            let pools = std::sync::Arc::make_mut(&mut set.pool_params);
            pools.values_mut().for_each(|pool| pool.bls_key = None);
        }),
    ];
    let vector = no_new_epoch(&State::read(snapshot!("1206")));
    for (field, change) in changes {
        let replay = replay_vector_with(&vector, Some(&change)).unwrap();
        match replay.verdict {
            Verdict::Diverges(what) if what.contains(field) => {}
            other => panic!("{field}: {other:?}"),
        }
    }
}

/// A failure of UTXO as LEDGER has it: `[1, [0, fields]]`.
fn of_utxo(fields: &[Item]) -> Item {
    list(&[head(0, 1), list(&[head(0, 0), list(fields)])])
}

/// `[supplied, expected]`.
fn mismatch(supplied: u64, expected: u64) -> Item {
    list(&[head(0, supplied), head(0, expected)])
}

/// A transaction that pays too small a fee, and whose input holds a lovelace more than it says.
/// UTXO checks the fee first, then the balance (`Dijkstra/Rules/Utxo.hs` L382 and L395; numbers and
/// forms L525-526), and no other rule has an objection.
#[test]
fn the_reason_of_a_dijkstra_refusal_is_compared() {
    let mut state = State::read(snapshot!("31"));
    let (slot, tx) = in_blocks(&[34]).remove(0);
    let output = [
        &[0, 29],
        &tx.address[..],
        &[0],
        &var_len(tx.coin + tx.fee + 1),
    ]
    .concat();
    // The input is at the address that the output goes to.
    assert_eq!(state.utxo[&tx.input][..32], output[..32]);
    state.utxo.insert(tx.input.clone(), output);
    // A fee of a million, whatever the size: `txFeePerByte`, `txFeeFixed`.
    let mut gov = members(&state.utxo_state[3]);
    let mut params = members(&gov[3]);
    params[0] = head(0, 0);
    params[1] = head(0, 1_000_000);
    gov[3] = list(&params);
    state.utxo_state[3] = list(&gov);

    let fee = of_utxo(&[head(0, 5), mismatch(tx.fee, 1_000_000)]);
    let balance = |consumed| of_utxo(&[head(0, 6), mismatch(consumed, tx.coin + tx.fee)]);
    let value = balance(tx.coin + tx.fee + 1);
    let mut vector = ledger_vector(&state, slot, &tx);

    // Without the reason only the refusal itself is known.
    assert!(matches!(verdict(&vector), Verdict::AgreedReject(_)));

    vector.failures_cbor = Some(list(&[fee.clone(), value.clone()]));
    assert_eq!(verdict(&vector), Verdict::SameReject);

    // A list without a length says the same.
    let open = [vec![0x9f], fee.clone(), value.clone(), vec![0xff]].concat();
    vector.failures_cbor = Some(open);
    assert_eq!(verdict(&vector), Verdict::SameReject);

    vector.failures_cbor = Some(list(&[value.clone(), fee.clone()]));
    diverges(
        &vector,
        "REASON_ORDER dugite=1.0.5+1.0.6 haskell=1.0.6+1.0.5",
    );
    vector.failures_cbor = Some(list(std::slice::from_ref(&fee)));
    diverges(&vector, "REASON_DIFFERS dugite=1.0.5+1.0.6 haskell=1.0.5");
    vector.failures_cbor = Some(list(&[fee, balance(tx.coin + tx.fee + 2)]));
    diverges(&vector, "REASON_DIFFERS");

    // What cardano-ledger refuses and dugite takes.
    let state = State::read(snapshot!("31"));
    let mut vector = ledger_vector(&state, slot, &tx);
    vector.failures_cbor = Some(list(&[value]));
    assert!(matches!(verdict(&vector), Verdict::Diverges(_)));
}

/// A KNOWN GAP of dugite, which this comparison found; both refuse. For an input that is not in the
/// UTxO, cardano-ledger tells `BadInputsUTxO` twice, of the UTxO before and after the
/// sub-transactions, and `ValueNotConservedUTxO`, to which the input adds nothing
/// (`Dijkstra/Rules/Utxo.hs` L375-402). dugite tells the first only. When it tells them all, this
/// test has to expect [`Verdict::SameReject`].
#[test]
fn a_spent_input_is_told_shorter_than_by_cardano_ledger() {
    let state = State::read(snapshot!("31"));
    let (slot, tx) = in_blocks(&[34]).remove(0);
    let id = [head(2, 32), tx.input[..32].to_vec()].concat();
    let inputs = [head(6, 258), list(&[list(&[id, head(0, 0)])])].concat();
    let bad_inputs = of_utxo(&[head(0, 1), inputs]);
    let value = of_utxo(&[head(0, 6), mismatch(0, tx.coin + tx.fee)]);
    let mut vector = ledger_vector(&state.after(&tx), slot, &tx);
    vector.failures_cbor = Some(list(&[bad_inputs.clone(), bad_inputs, value]));
    diverges(
        &vector,
        "REASON_DIFFERS dugite=1.0.1 haskell=1.0.1+1.0.1+1.0.6 pre=none",
    );
}

/// The order of the failures is judged in Dijkstra only: Conway's has another reason.
#[test]
fn the_order_of_failures_counts_in_dijkstra() {
    let (a, b) = (vec![0x81, 0x01], vec![0x81, 0x02]);
    let (ab, ba) = ([a.clone(), b.clone()], [b, a.clone()]);
    assert_eq!(compare_reasons(Era::Conway, &ab, &ba), None);
    assert!(compare_reasons(Era::Dijkstra, &ab, &ba).is_some());
    assert!(compare_reasons(Era::Conway, &ab, &[a.clone(), a]).is_some());
}

/// A vector's files: the era, and what is refused rather than guessed.
#[test]
fn a_vector_directory_names_its_era() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        std::fs::write(dir.path().join(format!("conformance_dump_{name}")), bytes).unwrap()
    };
    for part in ["ctx", "env", "st", "sig"] {
        write(&format!("{part}.cbor"), &[0xf6]);
    }
    assert_eq!(era_of(dir.path()), Ok(Era::Conway));
    write("era.txt", b"Dijkstra");
    let vector = decode_vector(dir.path()).unwrap();
    assert_eq!(vector.era, Era::Dijkstra);
    assert_eq!(vector.failures_cbor, None);
    write("failures.cbor", &[0x80]);
    let vector = decode_vector(dir.path()).unwrap();
    assert_eq!(vector.failures_cbor, Some(vec![0x80]));
    write("st_out.cbor", &[0xf6]);
    assert!(decode_vector(dir.path()).is_err(), "accepted and refused");
    write("era.txt", b"Euler");
    assert!(era_of(dir.path()).is_err());
}
