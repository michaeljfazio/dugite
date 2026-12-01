//! Output and body network checks, as cardano-ledger 95b369053fd3 runs them.
//!
//! * `Shelley/Rules/Utxo.hs` L481-493 `validateWrongNetwork netId outputs`:
//!   `filter (\a -> getNetwork a /= netId)`, the whole offending set reported.
//! * `Babbage/Rules/Utxo.hs` L399-412: `allOutputs` (the outputs AND the collateral
//!   return, `allSizedOutputsTxBodyF`) is what `validateWrongNetwork` runs on from
//!   Babbage; Conway reuses it. Alonzo (`Alonzo/Rules/Utxo.hs` L567) runs it on
//!   `outputs`.
//! * `Cardano/Ledger/Address.hs` L173-178 `getNetwork`: a bootstrap address is
//!   `Mainnet` without a network-magic attribute and `Testnet` with one (any magic).
//! * `Alonzo/Rules/Utxo.hs` L449-459 `validateWrongNetworkInTxBody netId txBody`:
//!   a declared body network id must equal the node's (`Babbage` L418, Conway via
//!   Babbage).
//!
//! Driven through `LedgerState::apply_block(ValidateAll)` with the node's network
//! set, and through the mempool validator.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::validate_transaction_with_pools;
use dugite_primitives::address::{Address, ByronAddress, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionBody, TransactionInput, TransactionOutput,
    TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
struct Row {
    era: Era,
    pv: u64,
}

const ALONZO: Row = Row {
    era: Era::Alonzo,
    pv: 6,
};
const BABBAGE: Row = Row {
    era: Era::Babbage,
    pv: 8,
};
const CONWAY: Row = Row {
    era: Era::Conway,
    pv: 9,
};

const FEE: u64 = 2_000_000;
const FUND_VALUE: u64 = 100_000_000;
const COLLATERAL_VALUE: u64 = 10_000_000;
const COLLATERAL_RETURN_VALUE: u64 = 9_000_000;
const KEY_SEED: [u8; 32] = [7u8; 32];
const TX_HASH: [u8; 32] = [0xC0; 32];

fn txin(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

fn key_hash() -> Hash28 {
    dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED)
        .unwrap()
        .verification_key()
        .hash()
}

fn vkey_witness() -> VKeyWitness {
    let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED).unwrap();
    VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(&TX_HASH),
    }
}

fn out(address: Address, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn shelley_addr(network: NetworkId, tag: u8) -> Address {
    Address::Enterprise(EnterpriseAddress {
        network,
        payment: Credential::VerificationKey(Hash28::from_bytes([tag; 28])),
    })
}

/// A Byron address `[tag24(bstr [root, attrs, 0]), crc]`. `magic` = the
/// network-magic attribute (key 2, `bytes(CBOR uint)`), `None` = an empty map.
fn byron_addr(magic: Option<u8>) -> Address {
    let mut inner = vec![0x83, 0x58, 0x1c];
    inner.extend([0x5Au8; 28]);
    match magic {
        None => inner.push(0xa0),
        Some(m) => inner.extend([0xa1, 0x02, 0x41, m]),
    }
    inner.push(0x00);
    let mut payload = vec![0x82, 0xd8, 0x18, 0x58, inner.len() as u8];
    payload.extend(&inner);
    payload.extend([0x1a, 0x00, 0x00, 0x00, 0x00]); // crc32: not read by this rule
    Address::Byron(ByronAddress { payload })
}

struct Built {
    utxos: Vec<(TransactionInput, TransactionOutput)>,
    tx: Transaction,
    params: ProtocolParameters,
    spent: TransactionInput,
}

impl Built {
    fn utxo_set(&self) -> UtxoSet {
        let mut s = UtxoSet::new();
        for (i, o) in &self.utxos {
            s.insert(i.clone(), o.clone());
        }
        s
    }
}

/// A key-only, `is_valid = true` transaction paying `address`, optionally with a
/// collateral input whose `collateral_return` pays `collateral_return`.
fn build(
    row: Row,
    node: NetworkId,
    address: Address,
    collateral_return: Option<Address>,
    body_network_id: Option<u8>,
) -> Built {
    let fund = txin(0x10);
    let collateral = txin(0x11);
    let own = shelley_addr(node, 0x01);
    let own = match own {
        Address::Enterprise(mut e) => {
            e.payment = Credential::VerificationKey(key_hash());
            Address::Enterprise(e)
        }
        a => a,
    };
    let utxos = vec![
        (fund.clone(), out(own.clone(), FUND_VALUE)),
        (collateral.clone(), out(own, COLLATERAL_VALUE)),
    ];
    let mut body = TransactionBody {
        inputs: vec![fund.clone()],
        outputs: vec![out(address, FUND_VALUE - FEE)],
        fee: Lovelace(FEE),
        ttl: None,
        certificates: vec![],
        withdrawals: BTreeMap::new(),
        auxiliary_data_hash: None,
        validity_interval_start: None,
        mint: BTreeMap::new(),
        script_data_hash: None,
        collateral: vec![],
        required_signers: vec![],
        network_id: body_network_id,
        collateral_return: None,
        total_collateral: None,
        reference_inputs: vec![],
        update: None,
        voting_procedures: BTreeMap::new(),
        proposal_procedures: vec![],
        treasury_value: None,
        donation: None,
        sub_transactions: vec![],
        account_balance_intervals: vec![],
        direct_deposits: BTreeMap::new(),
        guards: vec![],
    };
    if let Some(ret) = collateral_return {
        body.collateral = vec![collateral];
        body.collateral_return = Some(out(ret, COLLATERAL_RETURN_VALUE));
    }
    let witness_set = TransactionWitnessSet {
        vkey_witnesses: vec![vkey_witness()],
        native_scripts: vec![],
        bootstrap_witnesses: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_data: vec![],
        redeemers: vec![],
        raw_redeemers_cbor: None,
        raw_plutus_data_cbor: None,
        original_script_data_hash: None,
    };
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = row.pv;
    let tx = Transaction {
        era: row.era,
        hash: Hash32::from_bytes(TX_HASH),
        body,
        witness_set,
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    Built {
        utxos,
        tx,
        params,
        spent: fund,
    }
}

fn block_of(tx: Transaction, row: Row) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1u8; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            prev_nonce: None,
            block_number: BlockNo(1),
            slot: SlotNo(1),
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
                major: row.pv,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: row.era,
        raw_cbor: None,
        byron: None,
    }
}

/// Apply as a one-transaction block on a node of network `node`.
fn apply_one(b: &Built, row: Row, node: NetworkId) -> (LedgerState, Result<(), String>) {
    let mut ledger = LedgerState::new(b.params.clone());
    ledger.epochs.protocol_params = b.params.clone();
    ledger.epoch_length = 100;
    ledger.node_network = Some(node);
    for (i, o) in &b.utxos {
        ledger.utxo.utxo_set.insert(i.clone(), o.clone());
    }
    let r = ledger
        .apply_block(
            &block_of(b.tx.clone(), row),
            BlockValidationMode::ValidateAll,
        )
        .map_err(|e| format!("{e:?}"));
    (ledger, r)
}

/// The mempool validator, on a node of network `node`.
fn admit(b: &Built, node: NetworkId) -> Result<(), String> {
    validate_transaction_with_pools(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(node),
        None,
        None,
        None,
        None,
        None,
    )
    .map_err(|e| format!("{e:?}"))
}

fn other(n: NetworkId) -> NetworkId {
    match n {
        NetworkId::Mainnet => NetworkId::Testnet,
        NetworkId::Testnet => NetworkId::Mainnet,
    }
}

/// `frag` is one fragment or several joined by `|`, any of which may appear: the
/// block path prints the error with `Display`, the mempool path with `Debug`.
fn has(e: &str, frag: &str) -> bool {
    frag.split('|').any(|f| e.contains(f))
}

/// Both layers must give the same verdict. `refused_for` is a fragment of the
/// refusal, `None` = applied/admitted.
fn check(b: &Built, row: Row, node: NetworkId, refused_for: Option<&str>, label: &str) {
    let (ledger, r) = apply_one(b, row, node);
    let m = admit(b, node);
    match refused_for {
        None => {
            r.unwrap_or_else(|e| panic!("{label}: applies: {e}"));
            assert!(!ledger.utxo.utxo_set.contains(&b.spent), "{label}");
            m.unwrap_or_else(|e| panic!("{label}: admitted: {e}"));
        }
        Some(frag) => {
            let e = r.expect_err(&format!("{label}: the block is refused"));
            assert!(has(&e, frag), "{label}: refused for {frag}: {e}");
            assert!(
                ledger.utxo.utxo_set.contains(&b.spent),
                "{label}: untouched"
            );
            let e = m.expect_err(&format!("{label}: the mempool refuses"));
            assert!(has(&e, frag), "{label}: mempool refuses for {frag}: {e}");
        }
    }
}

const NODES: [NetworkId; 2] = [NetworkId::Mainnet, NetworkId::Testnet];
const ROWS: [Row; 3] = [ALONZO, BABBAGE, CONWAY];

/// Control: every address on the node's own network applies, so each refusal
/// below is the network check's doing.
#[test]
fn control_addresses_on_the_nodes_network_apply() {
    for row in ROWS {
        for node in NODES {
            let magic = (node == NetworkId::Testnet).then_some(1);
            let b = build(row, node, shelley_addr(node, 0x33), None, None);
            check(&b, row, node, None, &format!("{row:?} {node:?} shelley"));
            let b = build(row, node, byron_addr(magic), None, None);
            check(&b, row, node, None, &format!("{row:?} {node:?} byron"));
        }
    }
    for row in [BABBAGE, CONWAY] {
        for node in NODES {
            let b = build(
                row,
                node,
                shelley_addr(node, 0x33),
                Some(shelley_addr(node, 0x34)),
                None,
            );
            check(&b, row, node, None, &format!("{row:?} {node:?} collateral"));
        }
    }
}

/// A Shelley output on the other network is refused in every era (already so).
#[test]
fn a_shelley_output_on_the_wrong_network_is_refused() {
    for row in ROWS {
        for node in NODES {
            let b = build(row, node, shelley_addr(other(node), 0x33), None, None);
            check(
                &b,
                row,
                node,
                Some("WrongNetworkInOutput"),
                &format!("{row:?} {node:?}"),
            );
        }
    }
}

/// From Babbage the collateral return is an output for `validateWrongNetwork`.
#[test]
fn a_collateral_return_on_the_wrong_network_is_refused_from_babbage() {
    for row in [BABBAGE, CONWAY] {
        for node in NODES {
            let b = build(
                row,
                node,
                shelley_addr(node, 0x33),
                Some(shelley_addr(other(node), 0x34)),
                None,
            );
            check(
                &b,
                row,
                node,
                Some("WrongNetworkInOutput"),
                &format!("{row:?} {node:?}"),
            );
        }
    }
}

/// `getNetwork` of a bootstrap address: no magic is `Mainnet`, a magic is
/// `Testnet`. So a Byron output without the magic is on the wrong network for a
/// testnet node, and one with it is on the wrong network for a mainnet node.
#[test]
fn a_byron_output_is_on_the_network_its_magic_says() {
    for row in ROWS {
        let b = build(row, NetworkId::Testnet, byron_addr(None), None, None);
        check(
            &b,
            row,
            NetworkId::Testnet,
            Some("WrongNetworkInOutput"),
            &format!("{row:?} testnet node, no magic"),
        );
        // Preview's magic (2) and an arbitrary one, including mainnet's own value
        // as a key-2 attribute: key 2 present is `NetworkTestnet _` whatever it holds.
        for magic in [1u8, 2, 0x17] {
            let b = build(row, NetworkId::Mainnet, byron_addr(Some(magic)), None, None);
            check(
                &b,
                row,
                NetworkId::Mainnet,
                Some("WrongNetworkInOutput"),
                &format!("{row:?} mainnet node, magic {magic}"),
            );
        }
    }
}

/// The collateral return can be a Byron address too.
#[test]
fn a_byron_collateral_return_is_checked_as_well() {
    for row in [BABBAGE, CONWAY] {
        let b = build(
            row,
            NetworkId::Testnet,
            shelley_addr(NetworkId::Testnet, 0x33),
            Some(byron_addr(None)),
            None,
        );
        check(
            &b,
            row,
            NetworkId::Testnet,
            Some("WrongNetworkInOutput"),
            &format!("{row:?}"),
        );
    }
}

/// `WrongNetworkInTxBody`: the body's id is compared with the NODE's, whatever the
/// outputs hold. Here every output is a mainnet Byron address (`getNetwork` =
/// `Mainnet`), so the output check passes on a mainnet node and only the body's
/// `network_id = 0` is wrong.
#[test]
fn a_body_network_id_other_than_the_nodes_is_refused() {
    for row in ROWS {
        let b = build(row, NetworkId::Mainnet, byron_addr(None), None, Some(0));
        check(
            &b,
            row,
            NetworkId::Mainnet,
            Some("NetworkMismatch|WrongNetworkInTxBody"),
            &format!("{row:?} mainnet node, body testnet"),
        );
        let b = build(row, NetworkId::Testnet, byron_addr(Some(1)), None, Some(1));
        check(
            &b,
            row,
            NetworkId::Testnet,
            Some("NetworkMismatch|WrongNetworkInTxBody"),
            &format!("{row:?} testnet node, body mainnet"),
        );
        // The matching id passes.
        let b = build(row, NetworkId::Mainnet, byron_addr(None), None, Some(1));
        check(
            &b,
            row,
            NetworkId::Mainnet,
            None,
            &format!("{row:?} mainnet node, body mainnet"),
        );
    }
}

/// `node_network` is `#[serde(skip)]`: a ledger restored from a native snapshot has
/// it unset, and so does one built from genesis. Haskell's `Globals.networkId` is
/// always known, so a restored ledger must refuse a mismatching body network id,
/// output and collateral return just as a ledger the node never restarted does.
///
/// This restores the way the node does: `save_snapshot`, `load_snapshot`, then the
/// startup fixup's `set_shelley_transition(.., network_magic)`.
#[test]
fn a_ledger_restored_from_a_snapshot_still_checks_the_network() {
    let dir = std::env::temp_dir().join(format!("1400-restore-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (node, magic) in [
        (NetworkId::Mainnet, 764_824_073u64),
        (NetworkId::Testnet, 2),
    ] {
        for row in ROWS {
            // The body declares the other network; the outputs are fine for the node.
            let other_id = if node == NetworkId::Mainnet { 0 } else { 1 };
            let b = build(row, node, byron_addr(None), None, Some(other_id));
            let b = if node == NetworkId::Testnet {
                build(row, node, byron_addr(Some(2)), None, Some(other_id))
            } else {
                b
            };
            let mut live = LedgerState::new(b.params.clone());
            live.epochs.protocol_params = b.params.clone();
            live.epoch_length = 100;
            live.node_network = Some(node);
            let path = dir.join(format!("{node:?}-{}.bin", row.pv));
            live.save_snapshot(&path).unwrap();

            let mut restored = LedgerState::load_snapshot(&path).unwrap();
            restored.set_shelley_transition(0, 21_600, magic);
            for (i, o) in &b.utxos {
                restored.utxo.utxo_set.insert(i.clone(), o.clone());
            }
            let label = format!("{row:?} {node:?}");
            assert_eq!(restored.node_network, Some(node), "{label}: network known");
            let e = restored
                .apply_block(
                    &block_of(b.tx.clone(), row),
                    BlockValidationMode::ValidateAll,
                )
                .expect_err(&format!("{label}: a restored ledger refuses the body id"));
            assert!(
                format!("{e:?}").contains("WrongNetworkInTxBody"),
                "{label}: {e:?}"
            );
            assert!(restored.utxo.utxo_set.contains(&b.spent), "{label}");
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A rollback below the in-memory window replaces the whole ledger with a
/// snapshot (`adopt_snapshot_state`). `node_network` and `network_magic` are not
/// in a snapshot, so the replacement has none and mainnet's magic: the `networkId`
/// checks would go inert again, and the Byron rules would read the wrong magic.
#[test]
fn adopting_a_snapshot_keeps_the_network_and_the_magic() {
    let dir = std::env::temp_dir().join(format!("1400-adopt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for row in ROWS {
        let node = NetworkId::Testnet;
        let magic = 2u64;
        // The body declares mainnet on a testnet node.
        let b = build(row, node, byron_addr(Some(2)), None, Some(1));
        let mut live = LedgerState::new(b.params.clone());
        live.epochs.protocol_params = b.params.clone();
        live.epoch_length = 100;
        live.set_shelley_transition(0, 21_600, magic);
        live.node_network = Some(node);
        let path = dir.join(format!("{}.bin", row.pv));
        live.save_snapshot(&path).unwrap();

        // What a deep rollback does: load a snapshot, adopt it into the live ledger.
        let loaded = LedgerState::load_snapshot(&path).unwrap();
        assert_eq!(loaded.node_network, None, "a snapshot carries no network");
        assert_eq!(
            loaded.network_magic,
            NetworkId::Mainnet.magic(),
            "a snapshot carries no magic"
        );
        live.adopt_snapshot_state(loaded);

        let label = format!("{row:?}");
        assert_eq!(live.node_network, Some(node), "{label}: network kept");
        assert_eq!(live.network_magic, magic, "{label}: magic kept");
        for (i, o) in &b.utxos {
            live.utxo.utxo_set.insert(i.clone(), o.clone());
        }
        let e = live
            .apply_block(
                &block_of(b.tx.clone(), row),
                BlockValidationMode::ValidateAll,
            )
            .expect_err(&format!("{label}: still refuses the wrong body id"));
        assert!(
            format!("{e:?}").contains("WrongNetworkInTxBody"),
            "{label}: {e:?}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}
