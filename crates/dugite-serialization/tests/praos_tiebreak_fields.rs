//! The two header fields chain selection reads for an equal-length tiebreak,
//! `comparePraos` (ouroboros-consensus 5.4.0.1
//! `Protocol/Praos/Common.hs:125-160`): the VRF output and the opcert issue
//! number. Restart recovery decodes stored blocks with `decode_block_minimal` and
//! orders equal-length tips by them, so they must be exactly the fields Haskell
//! reads.
//!
//! Which VRF output is the tiebreak:
//! - TPraos (Shelley through Alonzo, two VRF certificates): the LEADER
//!   certificate. `Shelley/Protocol/TPraos.hs:139`
//!   `pTieBreakVRFValue = certifiedOutput . SL.bheaderL . SL.bhbody`
//!   (`bheaderL` is the leader VRF; the nonce certificate is `bheaderEta`).
//! - Praos (Babbage, Conway, one certificate): `Shelley/Protocol/Praos.hs:142`
//!   `pTieBreakVRFValue = certifiedOutput . hbVrfRes . headerBody`.
//!
//! The expected values were read straight from the raw CBOR of each real block
//! by a separate hand-written CBOR walk (header body `[.., vrf, ..]` positions
//! from the CDDL: TPraos body = array(15) with the nonce VRF at 5, the leader
//! VRF at 6 and the opcert counter at 10; Praos body = array(10) with the VRF
//! at 5 and the opcert `[hot, counter, kes_period, sigma]` at 8). Nothing here
//! calls the decoder under test to compute them.

use dugite_serialization::decode_block_minimal;

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

struct Expected {
    vector: &'static str,
    slot: u64,
    issuer_prefix: &'static str,
    /// The output Haskell compares: the leader certificate's for TPraos.
    tiebreak_vrf: &'static str,
    /// The OTHER certificate of a TPraos header (empty for Praos): it must not
    /// be what the decoder exposes as the tiebreak.
    nonce_vrf: &'static str,
    opcert_counter: u64,
}

const VECTORS: &[Expected] = &[
    Expected {
        vector: "shelley",
        slot: 7_948_610,
        issuer_prefix: "8b53207629f9a30e",
        tiebreak_vrf: "5620f9239d562aed34442b72c8bc840bb9a5ef897b470132430a02cd0ce69052a6ebb17896177180c1d88afed3d7614878549c5573c0f281d5dad2f29bda5a6d",
        nonce_vrf: "d266d923d59fc8a1b7e964dab2b6db804b494c202586eae8e2db929ca2361d9f01154c4a78b95a2e6bf19ebe98e775f894ad53971bd1ceeee125ee8473747d60",
        opcert_counter: 0,
    },
    Expected {
        vector: "mary",
        slot: 27_388_606,
        issuer_prefix: "cca475e401893077",
        tiebreak_vrf: "00063af76ceade8a17009a28ae666fc90d59b42e0c0a37d4f4537755a66bf2b76d8b7dac1b8bba2b09a5784ca6878d95cee62b6e9987cf3c8d7d22f71526313f",
        nonce_vrf: "ec7d0f21df996a302d64f5700d24c11595d95cf30e755295575d9a33bdc9e0a49f777c501e0018161595b8d417e2ef3643f0315dc5f1ff63a2806a7c5c635eb8",
        opcert_counter: 4,
    },
    Expected {
        vector: "alonzo",
        slot: 0,
        issuer_prefix: "ae29c552228a08f3",
        tiebreak_vrf: "382451611f106d9facd22b99073f02ac60f5208e0f8e7527240c402bcc49bbe5622008183796aac445de366b26362243a4b50815b53de5b2b8e2079d074a7867",
        nonce_vrf: "d5d31f8db50a4598ced210857fba94a9821f65b86fe4b567516942ba31f7bc935b7e966e554c1e4ef7c86ead2588aa0c648d96efb2ab77b79743d0330b7a0c48",
        opcert_counter: 0,
    },
    Expected {
        vector: "babbage",
        slot: 259_215,
        issuer_prefix: "23bb0a21009d999b",
        tiebreak_vrf: "44aebf1f5e1cf59e0f3ee32c013d5a93e9bf5caf7bc4cd90a244b0c2ee7f35dcf24fca1a1bbd8cce0f56edb617023979ca1bcd577520421fc3b0ccf7fc76da74",
        nonce_vrf: "",
        opcert_counter: 0,
    },
    Expected {
        vector: "conway",
        slot: 105_840_039,
        issuer_prefix: "dbb5b4f3c230034a",
        tiebreak_vrf: "28384796457b53d8d5eee61dd85833b98364f2a66575036744316bacbfbd6a29005a7c8bf7933477322ce6b7369d2674b6bc7669850a2503438ad35bec6029b8",
        nonce_vrf: "",
        opcert_counter: 15,
    },
];

#[test]
fn the_tiebreak_fields_of_real_blocks_are_the_ones_haskell_reads() {
    for e in VECTORS {
        let block = decode_block_minimal(&load_vector(e.vector))
            .unwrap_or_else(|err| panic!("{}: decode failed: {err}", e.vector));
        let h = &block.header;
        assert_eq!(h.slot.0, e.slot, "{}: slot", e.vector);
        assert!(
            hex::encode(&h.issuer_vkey).starts_with(e.issuer_prefix),
            "{}: issuer",
            e.vector
        );
        assert_eq!(
            hex::encode(&h.vrf_result.output),
            e.tiebreak_vrf,
            "{}: the VRF output the tiebreak compares",
            e.vector
        );
        if !e.nonce_vrf.is_empty() {
            assert_ne!(
                hex::encode(&h.vrf_result.output),
                e.nonce_vrf,
                "{}: the tiebreak must be the LEADER certificate, not the nonce one",
                e.vector
            );
        }
        assert_eq!(
            h.operational_cert.sequence_number, e.opcert_counter,
            "{}: opcert issue number",
            e.vector
        );
    }
}
