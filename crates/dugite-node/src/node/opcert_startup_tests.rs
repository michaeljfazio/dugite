//! The operational certificate at startup, through the real `Node::new` path.
//!
//! cardano-node 11.2.3 checks exactly one thing when it loads forging
//! credentials: that the KES key it was given is the one the certificate
//! names (`opCertKesKeyCheck`, `Cardano.Node.Protocol.Shelley` L210-227,
//! error `MismatchedKesKey`). It does not verify the certificate's cold-key
//! signature and does not look at the KES period; see the note in
//! `forge::BlockProducerCredentials::load`.
use std::path::{Path, PathBuf};

use dugite_crypto::keys::PaymentSigningKey;

use super::era_tag_tests::{shelley_genesis_json, try_build_node_with_credentials};
use super::NodeConfig;

/// CBOR byte string holding `data` (all lengths here are under 65536).
pub(super) fn cbor_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = match data.len() {
        n @ 0..=23 => vec![0x40 | n as u8],
        n @ 24..=255 => vec![0x58, n as u8],
        n => {
            let n = n as u16;
            vec![0x59, (n >> 8) as u8, n as u8]
        }
    };
    out.extend_from_slice(data);
    out
}

pub(super) fn text_envelope(dir: &Path, name: &str, type_: &str, cbor: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!(
            r#"{{"type":"{type_}","description":"","cborHex":"{}"}}"#,
            hex::encode(cbor)
        ),
    )
    .expect("write key file");
    path
}

/// How the opcert's signature is made.
enum Sigma {
    /// The cold key signs the certificate, as `cardano-cli node issue-op-cert`.
    Signed,
    /// 64 zero bytes: not a signature of anything.
    AllZero,
}

/// VRF key, KES key and opcert files in the order `Node::new` takes them. The
/// KES key is generated from `kes_seed`; the opcert names the KES key
/// generated from `opcert_kes_seed` (the same seed for a matching pair).
fn credential_files(dir: &Path, kes_seed: u8, opcert_kes_seed: u8, sigma: Sigma) -> [PathBuf; 3] {
    let vrf = text_envelope(
        dir,
        "vrf.skey",
        "VrfSigningKey_PraosVRF",
        &cbor_bytes(&[7u8; 32]),
    );
    let (kes_sk, _) = dugite_crypto::kes::kes_keygen(&[kes_seed; 32]).expect("kes keygen");
    let kes = text_envelope(
        dir,
        "kes.skey",
        "KesSigningKey_ed25519_kes_2^6",
        &cbor_bytes(&kes_sk),
    );
    let (_, opcert_kes_pk) =
        dugite_crypto::kes::kes_keygen(&[opcert_kes_seed; 32]).expect("kes keygen");
    let cold = PaymentSigningKey::generate();
    let cold_vk = cold.verification_key().to_bytes();
    let sigma = match sigma {
        Sigma::Signed => cold.sign(&dugite_crypto::ocert::ocert_signable_bytes(
            &opcert_kes_pk,
            0,
            0,
        )),
        Sigma::AllZero => vec![0u8; 64],
    };
    // [[kes_vkey, sequence 0, kes period 0, sigma], cold_vkey]
    let mut opcert = vec![0x82, 0x84];
    opcert.extend(cbor_bytes(&opcert_kes_pk[..32]));
    opcert.extend([0x00, 0x00]);
    opcert.extend(cbor_bytes(&sigma));
    opcert.extend(cbor_bytes(&cold_vk));
    let opcert = text_envelope(dir, "opcert.cert", "NodeOperationalCertificate", &opcert);
    [vrf, kes, opcert]
}

/// `Node::new` on a temp database with these credentials.
fn start(credentials: impl FnOnce(&Path) -> [PathBuf; 3]) -> anyhow::Result<bool> {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        shelley_genesis_json(10, 40),
    )
    .expect("write genesis");
    let credentials = credentials(dir.path());
    let config = NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        network_magic: Some(42),
        ..NodeConfig::default()
    };
    try_build_node_with_credentials(
        dir.path(),
        dugite_storage::StorageConfig::default(),
        config,
        Some(credentials),
    )
    .map(|node| node.forging.is_enabled())
}

/// A certificate that names the supplied KES key: the node starts and forges.
#[tokio::test(flavor = "multi_thread")]
async fn a_matching_opcert_and_kes_key_start_as_a_block_producer() {
    let forges = start(|d| credential_files(d, 0xAB, 0xAB, Sigma::Signed))
        .unwrap_or_else(|e| panic!("Node::new with a valid opcert: {e:#}"));
    assert!(forges, "a valid credential set must start the node forging");
}

/// A certificate naming a DIFFERENT KES key (a stale certificate paired with a
/// rotated KES key): cardano-node's `MismatchedKesKey`. The node is refused at
/// startup instead of forging blocks every peer rejects.
#[tokio::test(flavor = "multi_thread")]
async fn an_opcert_naming_another_kes_key_is_refused_at_startup() {
    let err = match start(|d| credential_files(d, 0xAB, 0xCD, Sigma::Signed)) {
        Ok(_) => panic!("a mismatched KES key must be refused by Node::new"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("The KES key provided at: \"")
            && err.contains("kes.skey\" does not match the KES key specified in the operational certificate at: \"")
            && err.contains("opcert.cert\""),
        "cardano-node's MismatchedKesKey text: {err}"
    );
}

/// Parity, not endorsement: cardano-node 11.2.3 does not verify the cold-key
/// signature when it loads the credentials, so an all-zero signature loads
/// there too. Peers then reject the blocks (`InvalidSignatureOCERT`); that is
/// the Haskell node's behaviour and dugite matches it. Adding a signature
/// check would refuse to start where cardano-node starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_all_zero_signature_loads_as_it_does_in_cardano_node() {
    let forges = start(|d| credential_files(d, 0xAB, 0xAB, Sigma::AllZero))
        .unwrap_or_else(|e| panic!("cardano-node 11.2.3 loads this opcert: {e:#}"));
    assert!(forges);
}
