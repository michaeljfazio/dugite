//! The ledger hashes a native script over its ORIGINAL wire bytes, recovered by re-reading
//! the raw witness set / output under the TRANSACTION'S era (`tx.era`). A tag-6 script is
//! readable only under Dijkstra's grammar, so this pins that the era the ledger passes is
//! the tx's own, not a constant:
//!
//! - a Dijkstra tx whose tag-6 script is spelled non-canonically (indefinite outer array)
//!   validates clean, because the hash over the original bytes matches the locked address;
//! - the same decoded tx relabelled `Era::Conway` does not, since Conway's grammar cannot
//!   read the script, the extractor yields nothing, and the ledger refuses the witness
//!   for its missing original bytes (this state is unreachable from the wire, where a Conway tx with tag 6
//!   never decodes; it only distinguishes `tx.era` from a constant).
//!
//! Both sites are covered for the Dijkstra tx: the witness set and a reference script on a
//! reference input. Only the witness set is re-read under `tx.era`: a reference script keeps
//! the bytes it was decoded from on `ScriptRef::NativeScript` (its `MemoBytes`, fixed when
//! the output was decoded, as in Haskell), so relabelling the spending tx cannot change its
//! hash (#1275).
//! (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5: Conway's `Timelock`
//! `decRaw n = Invalid n`, `Allegra/Scripts.hs:245`; `Dijkstra/Scripts.hs:291` accepts 6.)

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::LedgerState;
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_transaction, decode_transaction_output};

const LOCKED_ID: [u8; 32] = [0x71; 32];
const REF_ID: [u8; 32] = [0x72; 32];
const FEE: u64 = 2_000_000;
const VALUE: u64 = 400_000_000;
const TTL: u64 = 1_000;
const DIJKSTRA_ERA_ID: u16 = 7;

/// `any[[6, [0, h]], [5, 2000]]` with an INDEFINITE outer array: its original bytes differ
/// from the canonical re-encode, so only the original-bytes path hashes it to the address.
fn tag6_script_indefinite() -> Vec<u8> {
    let mut v = vec![0x9f, 0x02, 0x82, 0x82, 0x06, 0x82, 0x00, 0x58, 0x1c];
    v.extend_from_slice(&[0x33; 28]);
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0, 0xff]);
    v
}

fn script_hash(script: &[u8]) -> dugite_primitives::hash::Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

fn locked_output(script: &[u8]) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(script_hash(script)),
        }),
        value: Value::lovelace(VALUE),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A reference-script output (`{0: addr, 1: coin, 3: #6.24([0, script])}`), decoded under
/// Dijkstra so it carries its raw bytes.
fn reference_output(script: &[u8]) -> TransactionOutput {
    let mut inner = vec![0x82, 0x00];
    inner.extend_from_slice(script);
    let mut o = vec![0xa3, 0x00, 0x58, 0x1d, 0x61];
    o.extend_from_slice(&[0xbb; 28]);
    o.extend_from_slice(&[0x01, 0x1a, 0x00, 0x98, 0x96, 0x80, 0x03, 0xd8, 0x18]);
    o.extend_from_slice(&[0x58, inner.len() as u8]);
    o.extend_from_slice(&inner);
    decode_transaction_output(DIJKSTRA_ERA_ID, &o).expect("Dijkstra reference output")
}

#[derive(Clone, Copy, Debug)]
enum Site {
    /// The script is in the witness set.
    Witness,
    /// The script is a reference script on a reference input.
    ReferenceInput,
    /// Both: the witness duplicates a script the reference input already provides.
    WitnessAndReference,
    /// The script is the minting policy of a mint, provided by a reference input.
    Mint,
}

impl Site {
    fn witness(self) -> bool {
        matches!(self, Site::Witness | Site::WitnessAndReference)
    }
    fn reference(self) -> bool {
        !matches!(self, Site::Witness)
    }
    fn mint(self) -> bool {
        matches!(self, Site::Mint)
    }
}

/// A Dijkstra tx (`array(3)`) spending `LOCKED_ID#0`, with the script in its witness set or
/// available through the reference input `REF_ID#0`.
fn tx_cbor(script: &[u8], site: Site) -> Vec<u8> {
    let reference = site.reference();
    let fields = 4 + u8::from(reference) + u8::from(site.mint());
    let mut body = vec![0xa0 + fields, 0x00, 0x81, 0x82, 0x58, 0x20];
    body.extend_from_slice(&LOCKED_ID);
    body.extend_from_slice(&[0x00, 0x01, 0x81, 0xa2, 0x00, 0x58, 0x1d, 0x61]);
    body.extend_from_slice(&[0xbb; 28]);
    body.extend_from_slice(&[0x01, 0x1a]);
    body.extend_from_slice(&((VALUE - FEE) as u32).to_be_bytes());
    body.extend_from_slice(&[0x02, 0x1a]);
    body.extend_from_slice(&(FEE as u32).to_be_bytes());
    body.extend_from_slice(&[0x03, 0x19]);
    body.extend_from_slice(&(TTL as u16).to_be_bytes());
    if site.mint() {
        // key 9: mint `{policy: {h'': 1}}`
        body.extend_from_slice(&[0x09, 0xa1, 0x58, 0x1c]);
        body.extend_from_slice(script_hash(script).as_bytes());
        body.extend_from_slice(&[0xa1, 0x40, 0x01]);
    }
    if reference {
        // key 18: reference inputs
        body.extend_from_slice(&[0x12, 0x81, 0x82, 0x58, 0x20]);
        body.extend_from_slice(&REF_ID);
        body.push(0x00);
    }
    let mut ws = vec![0xa0];
    if site.witness() {
        ws = vec![0xa1, 0x01, 0x81];
        ws.extend_from_slice(script);
    }
    let mut t = vec![0x83];
    t.extend(body);
    t.extend(ws);
    t.push(0xf6);
    t
}

fn validation_errors(era: Era, site: Site) -> Vec<String> {
    let script = tag6_script_indefinite();
    let mut tx = decode_transaction(DIJKSTRA_ERA_ID, &tx_cbor(&script, site))
        .unwrap_or_else(|e| panic!("{site:?}: Dijkstra decode: {e}"));
    assert_eq!(tx.era, Era::Dijkstra);
    // The tx is the decoded one; only its era label differs.
    tx.era = era;

    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 12;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo = UtxoSet::new();
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes(LOCKED_ID),
        index: 0,
    };
    let locked = locked_output(&script);
    ledger.utxo.utxo_set.insert(input.clone(), locked.clone());
    utxo.insert(input, locked);
    if site.reference() {
        let ref_in = TransactionInput {
            transaction_id: Hash32::from_bytes(REF_ID),
            index: 0,
        };
        let out = reference_output(&script);
        ledger.utxo.utxo_set.insert(ref_in.clone(), out.clone());
        utxo.insert(ref_in, out);
    }

    validate_transaction_with_context(
        &tx,
        &utxo,
        &ledger.epochs.protocol_params,
        100,
        tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64),
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
    .iter()
    .map(|e| e.to_string())
    .collect()
}

const SITES: [Site; 2] = [Site::Witness, Site::ReferenceInput];

#[test]
fn dijkstra_tx_with_a_tag6_script_validates() {
    for site in SITES {
        let errors = validation_errors(Era::Dijkstra, site);
        assert!(errors.is_empty(), "{site:?}: {errors:?}");
    }
}

/// The two rules that hash a reference script over its original bytes besides the
/// script-witness match: Rule 3c (a minting policy provided by a reference input) and the
/// extraneous-witness check (a witness that duplicates a reference script).
#[test]
fn dijkstra_reference_script_hash_uses_the_original_bytes_in_mint_and_extraneous_checks() {
    // Mint: the policy is the original-bytes hash of the reference script, so no
    // missing script (other errors, e.g. value balance, are not what is asserted).
    let errors = validation_errors(Era::Dijkstra, Site::Mint);
    assert!(
        !errors.iter().any(|e| e.contains("Missing script witness")),
        "mint: {errors:?}"
    );
    // Extraneous: the witness is the same script the reference input provides, so it is
    // reported (its hash matches the reference script's only over the original bytes).
    let errors = validation_errors(Era::Dijkstra, Site::WitnessAndReference);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("Extraneous script witness")),
        "witness + reference: {errors:?}"
    );
}

/// The ledger reads a witness script under `tx.era`: relabelled Conway, the original bytes
/// are unreadable, and the transaction is refused for that.
///
/// A reference script is not re-read: it carries the bytes its output was decoded from, so
/// the relabelled tx still validates through a reference input.
#[test]
fn the_same_tx_labelled_conway_does_not_validate() {
    let errors = validation_errors(Era::Conway, Site::Witness);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("original bytes of a native script witness are missing")),
        "witness: validation must depend on tx.era: {errors:?}"
    );
    let errors = validation_errors(Era::Conway, Site::ReferenceInput);
    assert!(
        errors.is_empty(),
        "reference input: the script's own bytes decide its hash: {errors:?}"
    );
}
