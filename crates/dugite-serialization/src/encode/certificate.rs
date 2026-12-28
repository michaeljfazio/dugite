use crate::cbor::*;
use dugite_primitives::transaction::*;

use super::governance::{encode_drep, encode_optional_anchor};
use super::transaction::{encode_plain_array, encode_tagged_set};

/// Encode a credential [type, hash]
pub(crate) fn encode_credential(cred: &dugite_primitives::credentials::Credential) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    match cred {
        dugite_primitives::credentials::Credential::VerificationKey(h) => {
            buf.extend(encode_uint(0));
            buf.extend(encode_hash28(h));
        }
        dugite_primitives::credentials::Credential::Script(h) => {
            buf.extend(encode_uint(1));
            buf.extend(encode_hash28(h));
        }
    }
    buf
}

/// Encode an anchor [url, data_hash]
pub(crate) fn encode_anchor(anchor: &Anchor) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    buf.extend(encode_text(&anchor.url));
    buf.extend(encode_hash32(&anchor.data_hash));
    buf
}

/// Encode a Rational as CBOR tag 30 [numerator, denominator]
pub(crate) fn encode_rational(r: &Rational) -> Vec<u8> {
    let mut buf = encode_tag(30);
    buf.extend(encode_array_header(2));
    buf.extend(encode_uint(r.numerator));
    buf.extend(encode_uint(r.denominator));
    buf
}

/// Encode a relay
pub(crate) fn encode_relay(relay: &Relay) -> Vec<u8> {
    match relay {
        Relay::SingleHostAddr { port, ipv4, ipv6 } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(0));
            match port {
                Some(p) => buf.extend(encode_uint(*p as u64)),
                None => buf.extend(encode_null()),
            }
            match ipv4 {
                Some(ip) => buf.extend(encode_bytes(ip)),
                None => buf.extend(encode_null()),
            }
            match ipv6 {
                Some(ip) => buf.extend(encode_bytes(ip)),
                None => buf.extend(encode_null()),
            }
            buf
        }
        Relay::SingleHostName { port, dns_name } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(1));
            match port {
                Some(p) => buf.extend(encode_uint(*p as u64)),
                None => buf.extend(encode_null()),
            }
            buf.extend(encode_text(dns_name));
            buf
        }
        Relay::MultiHostName { dns_name } => {
            let mut buf = encode_array_header(2);
            buf.extend(encode_uint(2));
            buf.extend(encode_text(dns_name));
            buf
        }
    }
}

/// Encode pool parameters. `dijkstra` writes the owners as the ledger does from version 9 on, a
/// set behind tag 258; the encoder of the earlier eras writes a plain array.
fn encode_pool_params(params: &PoolParams, dijkstra: bool) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend(encode_hash28(&params.operator));
    buf.extend(encode_hash32(&params.vrf_keyhash));
    // `withStakePoolParamsFlatEncoding`: nothing is written when there is no key.
    if let Some(key) = params.bls_key.as_ref().filter(|_| dijkstra) {
        buf.extend(encode_array_header(2));
        buf.extend(encode_bytes(&key.public_key));
        buf.extend(encode_bytes(&key.possession_proof));
    }
    buf.extend(encode_uint(params.pledge.0));
    buf.extend(encode_uint(params.cost.0));
    buf.extend(encode_rational(&params.margin));
    buf.extend(encode_bytes(&params.reward_account));

    if dijkstra {
        // `Set` and `StrictSeq` of `withStakePoolParamsFlatEncoding` (cardano-ledger 12.0.1
        // `State/StakePool.hs`).
        buf.extend(encode_tagged_set(&params.pool_owners, encode_hash28));
        buf.extend(encode_plain_array(&params.relays, encode_relay));
    } else {
        buf.extend(encode_array_header(params.pool_owners.len()));
        for owner in &params.pool_owners {
            buf.extend(encode_hash28(owner));
        }
        buf.extend(encode_array_header(params.relays.len()));
        for relay in &params.relays {
            buf.extend(encode_relay(relay));
        }
    }

    // pool_metadata
    match &params.pool_metadata {
        Some(meta) => buf.extend(encode_pool_metadata(meta)),
        None => buf.extend(encode_null()),
    }

    buf
}

/// Encode `pool_metadata = [url, metadata_hash]`.
pub(crate) fn encode_pool_metadata(meta: &PoolMetadata) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    buf.extend(encode_text(&meta.url));
    buf.extend(encode_bytes(&meta.hash));
    buf
}

/// Encode a certificate of a Dijkstra transaction.
pub fn encode_dijkstra_certificate(cert: &Certificate) -> Vec<u8> {
    let Certificate::PoolRegistration(params) = cert else {
        return encode_certificate(cert);
    };
    let mut buf = encode_array_header(10 + usize::from(params.bls_key.is_some()));
    buf.extend(encode_uint(3));
    buf.extend(encode_pool_params(params, true));
    buf
}

/// Encode a certificate, as the eras before Dijkstra have it
pub fn encode_certificate(cert: &Certificate) -> Vec<u8> {
    match cert {
        Certificate::StakeRegistration(cred) => {
            let mut buf = encode_array_header(2);
            buf.extend(encode_uint(0));
            buf.extend(encode_credential(cred));
            buf
        }
        Certificate::StakeDeregistration(cred) => {
            let mut buf = encode_array_header(2);
            buf.extend(encode_uint(1));
            buf.extend(encode_credential(cred));
            buf
        }
        Certificate::ConwayStakeRegistration {
            credential,
            deposit,
        } => {
            // Conway cert tag 7: Reg
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(7));
            buf.extend(encode_credential(credential));
            buf.extend(encode_uint(deposit.0));
            buf
        }
        Certificate::ConwayStakeDeregistration { credential, refund } => {
            // Conway cert tag 8: UnReg
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(8));
            buf.extend(encode_credential(credential));
            buf.extend(encode_uint(refund.0));
            buf
        }
        Certificate::StakeDelegation {
            credential,
            pool_hash,
        } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(2));
            buf.extend(encode_credential(credential));
            buf.extend(encode_hash28(pool_hash));
            buf
        }
        Certificate::PoolRegistration(params) => {
            let mut buf = encode_array_header(10);
            buf.extend(encode_uint(3));
            buf.extend(encode_pool_params(params, false));
            buf
        }
        Certificate::PoolRetirement { pool_hash, epoch } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(4));
            buf.extend(encode_hash28(pool_hash));
            buf.extend(encode_uint(*epoch));
            buf
        }
        Certificate::RegDRep {
            credential,
            deposit,
            anchor,
        } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(16));
            buf.extend(encode_credential(credential));
            buf.extend(encode_uint(deposit.0));
            buf.extend(encode_optional_anchor(anchor));
            buf
        }
        Certificate::UnregDRep { credential, refund } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(17));
            buf.extend(encode_credential(credential));
            buf.extend(encode_uint(refund.0));
            buf
        }
        Certificate::UpdateDRep { credential, anchor } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(18));
            buf.extend(encode_credential(credential));
            buf.extend(encode_optional_anchor(anchor));
            buf
        }
        Certificate::VoteDelegation { credential, drep } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(9));
            buf.extend(encode_credential(credential));
            buf.extend(encode_drep(drep));
            buf
        }
        Certificate::StakeVoteDelegation {
            credential,
            pool_hash,
            drep,
        } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(10));
            buf.extend(encode_credential(credential));
            buf.extend(encode_hash28(pool_hash));
            buf.extend(encode_drep(drep));
            buf
        }
        Certificate::RegStakeDeleg {
            credential,
            pool_hash,
            deposit,
        } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(11));
            buf.extend(encode_credential(credential));
            buf.extend(encode_hash28(pool_hash));
            buf.extend(encode_uint(deposit.0));
            buf
        }
        Certificate::CommitteeHotAuth {
            cold_credential,
            hot_credential,
        } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(14));
            buf.extend(encode_credential(cold_credential));
            buf.extend(encode_credential(hot_credential));
            buf
        }
        Certificate::CommitteeColdResign {
            cold_credential,
            anchor,
        } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(15));
            buf.extend(encode_credential(cold_credential));
            buf.extend(encode_optional_anchor(anchor));
            buf
        }
        Certificate::RegStakeVoteDeleg {
            credential,
            pool_hash,
            drep,
            deposit,
        } => {
            let mut buf = encode_array_header(5);
            buf.extend(encode_uint(13));
            buf.extend(encode_credential(credential));
            buf.extend(encode_hash28(pool_hash));
            buf.extend(encode_drep(drep));
            buf.extend(encode_uint(deposit.0));
            buf
        }
        Certificate::VoteRegDeleg {
            credential,
            drep,
            deposit,
        } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(12));
            buf.extend(encode_credential(credential));
            buf.extend(encode_drep(drep));
            buf.extend(encode_uint(deposit.0));
            buf
        }
        Certificate::GenesisKeyDelegation {
            genesis_hash,
            genesis_delegate_hash,
            vrf_keyhash,
        } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(5));
            // CDDL: genesishash / genesis_delegate_hash are $hash28 — the
            // enum stores them zero-PADDED in Hash32 (see the era decoders);
            // re-encode the first 28 bytes so decode->encode round-trips the
            // wire bytes exactly.
            buf.extend(encode_bytes(&genesis_hash.as_bytes()[..28]));
            buf.extend(encode_bytes(&genesis_delegate_hash.as_bytes()[..28]));
            buf.extend(encode_hash32(vrf_keyhash));
            buf
        }
        Certificate::MoveInstantaneousRewards { source, target } => {
            let mut buf = encode_array_header(2);
            buf.extend(encode_uint(6));
            // MIR body: [source, target]
            let mut mir_buf = encode_array_header(2);
            mir_buf.extend(encode_uint(match source {
                MIRSource::Reserves => 0,
                MIRSource::Treasury => 1,
            }));
            match target {
                MIRTarget::StakeCredentials(creds) => {
                    // Haskell `StakeAddressesMIR` is a bare `encCBOR` on
                    // `Map (Credential Staking) DeltaCoin` — generic Map
                    // instance — `encodeMap` semantics (#932). Shelley's
                    // pinned encoding version is exactly 2, so the <= 23
                    // definite / > 23 indefinite regime has applied since
                    // the first Shelley release.
                    mir_buf.extend(encode_map_open(creds.len()));
                    for (cred, amount) in creds {
                        mir_buf.extend(encode_credential(cred));
                        mir_buf.extend(encode_int(*amount as i128));
                    }
                    encode_map_close(&mut mir_buf, creds.len());
                }
                MIRTarget::OtherAccountingPot(coin) => {
                    mir_buf.extend(encode_uint(*coin));
                }
            }
            buf.extend(mir_buf);
            buf
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::{
        credentials::Credential,
        hash::{Hash28, Hash32},
        transaction::{
            Anchor, Certificate, DRep, MIRSource, MIRTarget, PoolMetadata, PoolParams, Rational,
            Relay,
        },
        value::Lovelace,
    };

    // ── helpers ──────────────────────────────────────────────────────────────

    fn zero28() -> Hash28 {
        Hash28::ZERO
    }

    fn zero32() -> Hash32 {
        Hash32::ZERO
    }

    fn key_cred() -> Credential {
        Credential::VerificationKey(zero28())
    }

    fn script_cred() -> Credential {
        Credential::Script(Hash28::from_bytes([0x02; 28]))
    }

    fn make_pool_params() -> PoolParams {
        PoolParams {
            operator: zero28(),
            vrf_keyhash: zero32(),
            pledge: Lovelace(500_000_000),
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator: 1,
                denominator: 20,
            },
            reward_account: vec![0xe0; 29],
            pool_owners: vec![zero28()],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }
    }

    // ── encode_credential ────────────────────────────────────────────────────

    /// VerificationKey encodes as array(2) [0, bstr(28)]
    #[test]
    fn test_encode_credential_key() {
        let encoded = encode_credential(&key_cred());
        // array(2) = 0x82, uint(0) = 0x00, then bstr(28)
        assert_eq!(encoded[0], 0x82, "array(2) header");
        assert_eq!(encoded[1], 0x00, "type tag 0 for VerificationKey");
        assert_eq!(encoded[2], 0x58, "bstr 1-byte length prefix");
        assert_eq!(encoded[3], 28, "hash length 28");
        assert_eq!(encoded.len(), 2 + 2 + 28, "total length");
    }

    /// Script encodes as array(2) [1, bstr(28)]
    #[test]
    fn test_encode_credential_script() {
        let encoded = encode_credential(&script_cred());
        assert_eq!(encoded[0], 0x82, "array(2) header");
        assert_eq!(encoded[1], 0x01, "type tag 1 for Script");
        assert_eq!(encoded[2], 0x58, "bstr 1-byte length prefix");
        assert_eq!(encoded[3], 28, "hash length 28");
        // hash bytes should all be 0x02
        assert!(encoded[4..].iter().all(|&b| b == 0x02));
    }

    // ── encode_anchor ────────────────────────────────────────────────────────

    /// Anchor encodes as array(2) [url, bstr(32)]
    #[test]
    fn test_encode_anchor_structure() {
        let anchor = Anchor {
            url: "https://example.com".to_string(),
            data_hash: zero32(),
        };
        let encoded = encode_anchor(&anchor);
        // array(2)
        assert_eq!(encoded[0], 0x82, "array(2) header");
        // text string prefix 0x73 = 0x60 | 19 (len of "https://example.com")
        assert_eq!(encoded[1], 0x60 | 19, "tstr header for 19-char url");
        // after url (1 + 19 = 20 bytes), hash32 starts
        let hash_start = 1 + 1 + 19; // array header + tstr header + url bytes
        assert_eq!(encoded[hash_start], 0x58, "bstr length-prefix for hash32");
        assert_eq!(encoded[hash_start + 1], 32, "hash32 length");
        assert_eq!(encoded.len(), 1 + 1 + 19 + 2 + 32);
    }

    // ── encode_rational ──────────────────────────────────────────────────────

    /// Rational encodes as tag(30) array(2) [numerator, denominator]
    #[test]
    fn test_encode_rational_tag_and_structure() {
        let r = Rational {
            numerator: 1,
            denominator: 20,
        };
        let encoded = encode_rational(&r);
        // tag(30) = 0xd8 0x1e
        assert_eq!(encoded[0], 0xd8, "CBOR tag major type");
        assert_eq!(encoded[1], 30, "tag value 30");
        // array(2)
        assert_eq!(encoded[2], 0x82, "array(2)");
        // numerator = 1
        assert_eq!(encoded[3], 0x01, "numerator = 1");
        // denominator = 20 = 0x14
        assert_eq!(encoded[4], 0x14, "denominator = 20");
    }

    #[test]
    fn test_encode_rational_large_values() {
        let r = Rational {
            numerator: 3,
            denominator: 100,
        };
        let encoded = encode_rational(&r);
        assert_eq!(encoded[0], 0xd8);
        assert_eq!(encoded[1], 30);
        assert_eq!(encoded[2], 0x82);
        // 3 fits in direct uint
        assert_eq!(encoded[3], 0x03);
        // 100 = 0x18 0x64
        assert_eq!(encoded[4], 0x18);
        assert_eq!(encoded[5], 100);
    }

    // ── encode_relay ─────────────────────────────────────────────────────────

    /// SingleHostAddr with all fields — array(4) [0, port, ipv4, ipv6]
    #[test]
    fn test_encode_relay_single_host_addr_all_fields() {
        let relay = Relay::SingleHostAddr {
            port: Some(3001),
            ipv4: Some([127, 0, 0, 1]),
            ipv6: None,
        };
        let encoded = encode_relay(&relay);
        // array(4)
        assert_eq!(encoded[0], 0x84, "array(4) header");
        assert_eq!(encoded[1], 0x00, "type tag 0");
        // port 3001 = 0x19 0x0b 0xb9
        assert_eq!(encoded[2], 0x19);
        let port = u16::from_be_bytes([encoded[3], encoded[4]]);
        assert_eq!(port, 3001);
        // ipv4 bstr(4) = 0x44 then 127 0 0 1
        assert_eq!(encoded[5], 0x44, "bstr(4) for ipv4");
        assert_eq!(&encoded[6..10], &[127, 0, 0, 1]);
        // ipv6 = null = 0xf6
        assert_eq!(encoded[10], 0xf6, "null for absent ipv6");
    }

    /// SingleHostAddr with no fields — all optional fields null
    #[test]
    fn test_encode_relay_single_host_addr_no_fields() {
        let relay = Relay::SingleHostAddr {
            port: None,
            ipv4: None,
            ipv6: None,
        };
        let encoded = encode_relay(&relay);
        assert_eq!(encoded[0], 0x84, "array(4)");
        assert_eq!(encoded[1], 0x00, "type 0");
        assert_eq!(encoded[2], 0xf6, "null port");
        assert_eq!(encoded[3], 0xf6, "null ipv4");
        assert_eq!(encoded[4], 0xf6, "null ipv6");
        assert_eq!(encoded.len(), 5);
    }

    /// SingleHostName — array(3) [1, port_or_null, dns_name]
    #[test]
    fn test_encode_relay_single_host_name_with_port() {
        let relay = Relay::SingleHostName {
            port: Some(6000),
            dns_name: "relay.example.com".to_string(),
        };
        let encoded = encode_relay(&relay);
        assert_eq!(encoded[0], 0x83, "array(3) header");
        assert_eq!(encoded[1], 0x01, "type tag 1");
        // port 6000 = 0x19 0x17 0x70
        assert_eq!(encoded[2], 0x19);
        let port = u16::from_be_bytes([encoded[3], encoded[4]]);
        assert_eq!(port, 6000);
        // dns_name as tstr
        let dns = "relay.example.com";
        assert_eq!(encoded[5], 0x60 | dns.len() as u8);
        assert_eq!(&encoded[6..6 + dns.len()], dns.as_bytes());
    }

    #[test]
    fn test_encode_relay_single_host_name_no_port() {
        let relay = Relay::SingleHostName {
            port: None,
            dns_name: "relay.pool.io".to_string(),
        };
        let encoded = encode_relay(&relay);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x01, "type 1");
        assert_eq!(encoded[2], 0xf6, "null port");
    }

    /// MultiHostName — array(2) [2, dns_name]
    #[test]
    fn test_encode_relay_multi_host_name() {
        let relay = Relay::MultiHostName {
            dns_name: "pool.example.com".to_string(),
        };
        let encoded = encode_relay(&relay);
        assert_eq!(encoded[0], 0x82, "array(2) header");
        assert_eq!(encoded[1], 0x02, "type tag 2");
        let dns = "pool.example.com";
        assert_eq!(encoded[2], 0x60 | dns.len() as u8);
        assert_eq!(&encoded[3..3 + dns.len()], dns.as_bytes());
        assert_eq!(encoded.len(), 3 + dns.len());
    }

    // ── encode_pool_params ───────────────────────────────────────────────────

    /// Pool params encodes operator hash, vrf_keyhash, pledge, cost, margin,
    /// reward_account, owners, relays, and metadata (or null).
    #[test]
    fn test_encode_pool_params_basic_structure() {
        let params = make_pool_params();
        let encoded = encode_pool_params(&params, false);

        // Starts with operator bstr(28) — 0x58 0x1c
        assert_eq!(encoded[0], 0x58, "operator bstr prefix");
        assert_eq!(encoded[1], 28, "operator length");

        // After operator (30 bytes), vrf_keyhash bstr(32) — 0x58 0x20
        let pos = 30; // 2 + 28
        assert_eq!(encoded[pos], 0x58, "vrf_keyhash bstr prefix");
        assert_eq!(encoded[pos + 1], 32, "vrf_keyhash length");

        // Not empty
        assert!(!encoded.is_empty());
    }

    #[test]
    fn test_encode_pool_params_null_metadata() {
        let params = make_pool_params();
        let encoded = encode_pool_params(&params, false);
        // Last byte should be 0xf6 (null) since pool_metadata is None
        assert_eq!(*encoded.last().unwrap(), 0xf6, "null pool_metadata");
    }

    /// `pmHash :: ByteArray`: every length decodes in every era, and the bytes are kept, so the
    /// certificate re-encodes to what was on the wire.
    #[test]
    fn a_pool_metadata_hash_of_any_length_is_kept_as_written() {
        use dugite_primitives::era::Era;
        for era in [Era::Shelley, Era::Mary, Era::Babbage, Era::Conway] {
            for len in [0usize, 1, 31, 32, 33, 64, 300] {
                let hash: Vec<u8> = (0..len).map(|i| i as u8 | 1).collect();
                let mut wire = vec![0x82, 0x63, b'f', b'o', b'o'];
                wire.extend(encode_bytes(&hash));
                let mut r = crate::decode::reader::Reader::for_era(&wire, era);
                let md = crate::decode::era_shelley::read_pool_metadata(&mut r)
                    .unwrap_or_else(|e| panic!("{era:?}, {len} bytes: {e}"))
                    .expect("not null");
                assert_eq!(md.hash, hash, "{era:?}, {len} bytes");
                assert_eq!(encode_pool_metadata(&md), wire, "{era:?}, {len} bytes");
            }
        }
    }

    /// `decodeByteArray` takes a definite string only (`Decoder.hs:1380-1384`).
    #[test]
    fn a_chunked_pool_metadata_hash_does_not_decode() {
        use dugite_primitives::era::Era;
        let wire = [
            &[0x82, 0x61, b'u', 0x5f, 0x54][..],
            &[0xab; 20],
            &[0x4d],
            &[0xcd; 13],
            &[0xff],
        ]
        .concat();
        for era in [Era::Shelley, Era::Conway, Era::Dijkstra] {
            let mut r = crate::decode::reader::Reader::for_era(&wire, era);
            assert!(
                crate::decode::era_shelley::read_pool_metadata(&mut r).is_err(),
                "{era:?}"
            );
        }
    }

    #[test]
    fn test_encode_pool_params_with_metadata() {
        let mut params = make_pool_params();
        params.pool_metadata = Some(PoolMetadata {
            url: "https://my.pool".to_string(),
            hash: vec![0; 32],
        });
        let encoded = encode_pool_params(&params, false);
        // Last byte should NOT be null — it should be part of hash32
        // The metadata section starts with array(2)
        // We just verify it doesn't end in 0xf6
        assert_ne!(*encoded.last().unwrap(), 0xf6, "non-null pool_metadata");
    }

    // ── encode_certificate ───────────────────────────────────────────────────

    /// StakeRegistration — array(2) tag=0
    #[test]
    fn test_encode_cert_stake_registration() {
        let cert = Certificate::StakeRegistration(key_cred());
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x82, "array(2)");
        assert_eq!(encoded[1], 0x00, "tag 0");
    }

    /// StakeDeregistration — array(2) tag=1
    #[test]
    fn test_encode_cert_stake_deregistration() {
        let cert = Certificate::StakeDeregistration(key_cred());
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x82, "array(2)");
        assert_eq!(encoded[1], 0x01, "tag 1");
    }

    /// StakeDelegation — array(3) tag=2
    #[test]
    fn test_encode_cert_stake_delegation() {
        let cert = Certificate::StakeDelegation {
            credential: key_cred(),
            pool_hash: zero28(),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x02, "tag 2");
    }

    /// PoolRegistration — array(10) tag=3
    #[test]
    fn test_encode_cert_pool_registration() {
        let cert = Certificate::PoolRegistration(make_pool_params());
        let encoded = encode_certificate(&cert);
        // array(10) = 0x8a
        assert_eq!(encoded[0], 0x8a, "array(10)");
        assert_eq!(encoded[1], 0x03, "tag 3");
    }

    /// PoolRetirement — array(3) tag=4
    #[test]
    fn test_encode_cert_pool_retirement() {
        let cert = Certificate::PoolRetirement {
            pool_hash: zero28(),
            epoch: 500,
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x04, "tag 4");
        // epoch 500 = 0x19 0x01 0xf4
        assert_eq!(encoded[encoded.len() - 3], 0x19);
        let epoch = u16::from_be_bytes([encoded[encoded.len() - 2], encoded[encoded.len() - 1]]);
        assert_eq!(epoch, 500);
    }

    /// GenesisKeyDelegation — array(4) tag=5
    #[test]
    fn test_encode_cert_genesis_key_delegation() {
        let cert = Certificate::GenesisKeyDelegation {
            genesis_hash: zero32(),
            genesis_delegate_hash: zero32(),
            vrf_keyhash: zero32(),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x84, "array(4)");
        assert_eq!(encoded[1], 0x05, "tag 5");
    }

    /// MoveInstantaneousRewards (OtherAccountingPot) — array(2) tag=6, inner array(2)
    #[test]
    fn test_encode_cert_move_instantaneous_rewards_other_pot() {
        let cert = Certificate::MoveInstantaneousRewards {
            source: MIRSource::Reserves,
            target: MIRTarget::OtherAccountingPot(1_000_000),
        };
        let encoded = encode_certificate(&cert);
        // Outer array(2)
        assert_eq!(encoded[0], 0x82, "outer array(2)");
        assert_eq!(encoded[1], 0x06, "tag 6");
        // MIR body: array(2) [source=0, coin]
        assert_eq!(encoded[2], 0x82, "inner array(2)");
        assert_eq!(encoded[3], 0x00, "source=Reserves(0)");
        // 1_000_000 = 0x1a 0x00 0x0f 0x42 0x40
        assert_eq!(encoded[4], 0x1a);
        let coin = u32::from_be_bytes([encoded[5], encoded[6], encoded[7], encoded[8]]);
        assert_eq!(coin, 1_000_000);
    }

    #[test]
    fn test_encode_cert_mir_treasury_source() {
        let cert = Certificate::MoveInstantaneousRewards {
            source: MIRSource::Treasury,
            target: MIRTarget::OtherAccountingPot(0),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[3], 0x01, "source=Treasury(1)");
    }

    /// ConwayStakeRegistration — array(3) tag=7
    #[test]
    fn test_encode_cert_conway_stake_registration() {
        let cert = Certificate::ConwayStakeRegistration {
            credential: key_cred(),
            deposit: Lovelace(2_000_000),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x07, "tag 7");
    }

    /// ConwayStakeDeregistration — array(3) tag=8
    #[test]
    fn test_encode_cert_conway_stake_deregistration() {
        let cert = Certificate::ConwayStakeDeregistration {
            credential: key_cred(),
            refund: Lovelace(2_000_000),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x08, "tag 8");
    }

    /// VoteDelegation — array(3) tag=9
    #[test]
    fn test_encode_cert_vote_delegation() {
        let cert = Certificate::VoteDelegation {
            credential: key_cred(),
            drep: DRep::Abstain,
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x09, "tag 9");
    }

    /// StakeVoteDelegation — array(4) tag=10 (0x0a)
    #[test]
    fn test_encode_cert_stake_vote_delegation() {
        let cert = Certificate::StakeVoteDelegation {
            credential: key_cred(),
            pool_hash: zero28(),
            drep: DRep::NoConfidence,
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x84, "array(4)");
        assert_eq!(encoded[1], 0x0a, "tag 10");
    }

    /// RegStakeDeleg — array(4) tag=11 (0x0b)
    #[test]
    fn test_encode_cert_reg_stake_deleg() {
        let cert = Certificate::RegStakeDeleg {
            credential: key_cred(),
            pool_hash: zero28(),
            deposit: Lovelace(2_000_000),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x84, "array(4)");
        assert_eq!(encoded[1], 0x0b, "tag 11");
    }

    /// VoteRegDeleg — array(4) tag=12 (0x0c)
    #[test]
    fn test_encode_cert_vote_reg_deleg() {
        let cert = Certificate::VoteRegDeleg {
            credential: key_cred(),
            drep: DRep::KeyHash(zero32()),
            deposit: Lovelace(2_000_000),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x84, "array(4)");
        assert_eq!(encoded[1], 0x0c, "tag 12");
    }

    /// RegStakeVoteDeleg — array(5) tag=13 (0x0d)
    #[test]
    fn test_encode_cert_reg_stake_vote_deleg() {
        let cert = Certificate::RegStakeVoteDeleg {
            credential: key_cred(),
            pool_hash: zero28(),
            drep: DRep::Abstain,
            deposit: Lovelace(2_000_000),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x85, "array(5)");
        assert_eq!(encoded[1], 0x0d, "tag 13");
    }

    /// CommitteeHotAuth — array(3) tag=14 (0x0e)
    #[test]
    fn test_encode_cert_committee_hot_auth() {
        let cert = Certificate::CommitteeHotAuth {
            cold_credential: key_cred(),
            hot_credential: script_cred(),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x0e, "tag 14");
    }

    /// CommitteeColdResign — array(3) tag=15 (0x0f)
    #[test]
    fn test_encode_cert_committee_cold_resign_no_anchor() {
        let cert = Certificate::CommitteeColdResign {
            cold_credential: key_cred(),
            anchor: None,
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x0f, "tag 15");
        // anchor = null = 0xf6 (last byte)
        assert_eq!(*encoded.last().unwrap(), 0xf6, "null anchor");
    }

    #[test]
    fn test_encode_cert_committee_cold_resign_with_anchor() {
        let cert = Certificate::CommitteeColdResign {
            cold_credential: key_cred(),
            anchor: Some(Anchor {
                url: "https://example.com".to_string(),
                data_hash: zero32(),
            }),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x0f, "tag 15");
        // anchor is present — last byte is NOT 0xf6
        assert_ne!(*encoded.last().unwrap(), 0xf6, "anchor present, not null");
    }

    /// RegDRep — array(4) tag=16 (0x10)
    #[test]
    fn test_encode_cert_reg_drep() {
        let cert = Certificate::RegDRep {
            credential: key_cred(),
            deposit: Lovelace(500_000_000),
            anchor: None,
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x84, "array(4)");
        assert_eq!(encoded[1], 0x10, "tag 16");
        assert_eq!(*encoded.last().unwrap(), 0xf6, "null anchor");
    }

    /// UnregDRep — array(3) tag=17 (0x11)
    #[test]
    fn test_encode_cert_unreg_drep() {
        let cert = Certificate::UnregDRep {
            credential: key_cred(),
            refund: Lovelace(500_000_000),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x11, "tag 17");
    }

    /// UpdateDRep — array(3) tag=18 (0x12)
    #[test]
    fn test_encode_cert_update_drep_no_anchor() {
        let cert = Certificate::UpdateDRep {
            credential: key_cred(),
            anchor: None,
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x12, "tag 18");
        assert_eq!(*encoded.last().unwrap(), 0xf6, "null anchor");
    }

    #[test]
    fn test_encode_cert_update_drep_with_anchor() {
        let cert = Certificate::UpdateDRep {
            credential: key_cred(),
            anchor: Some(Anchor {
                url: "https://drep.example.com".to_string(),
                data_hash: zero32(),
            }),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x12, "tag 18");
        assert_ne!(*encoded.last().unwrap(), 0xf6, "anchor present");
    }

    // ── MIR StakeCredentials variant ─────────────────────────────────────────

    #[test]
    fn test_encode_cert_mir_stake_credentials() {
        let cert = Certificate::MoveInstantaneousRewards {
            source: MIRSource::Reserves,
            target: MIRTarget::StakeCredentials(vec![(key_cred(), 1_000_000)]),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x82, "outer array(2)");
        assert_eq!(encoded[1], 0x06, "tag 6");
        assert_eq!(encoded[2], 0x82, "inner array(2)");
        assert_eq!(encoded[3], 0x00, "source=Reserves");
        // map(1) = 0xa1
        assert_eq!(encoded[4], 0xa1, "map(1) for 1 credential");
    }

    // ── DRep variants inside VoteDelegation ──────────────────────────────────

    #[test]
    fn test_encode_cert_vote_delegation_script_hash_drep() {
        let cert = Certificate::VoteDelegation {
            credential: key_cred(),
            drep: DRep::ScriptHash(Hash28::from_bytes([0xab; 28])),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83, "array(3)");
        assert_eq!(encoded[1], 0x09, "tag 9");
        // drep bytes follow the credential (30 bytes from position 2)
        // credential is array(2) [0x00, bstr(28)] = 32 bytes total (0x82 + 0x00 + 0x58 + 0x1c + 28)
        // just ensure encoded is non-empty and tag is correct
        assert!(encoded.len() > 5);
    }

    #[test]
    fn test_encode_cert_vote_delegation_keyhash_drep() {
        let cert = Certificate::VoteDelegation {
            credential: key_cred(),
            drep: DRep::KeyHash(zero32()),
        };
        let encoded = encode_certificate(&cert);
        assert_eq!(encoded[0], 0x83);
        assert_eq!(encoded[1], 0x09);
    }

    // ── #932: Haskell `encodeMap` semantics for the MIR credentials map ─────
    //
    // `MIRTarget::StakeAddressesMIR (Map (Credential Staking) DeltaCoin)` is
    // encoded via a bare `encCBOR m` on the Map — the generic
    // `EncCBOR (Map k v)` instance => `encodeMap` (oracle-verified
    // 2026-07-31). Shelley's pinned encoding version is exactly 2, so the
    // variable (<= 23 definite / > 23 indefinite) regime has applied since
    // the first Shelley release. Wire prefix is
    // array(2)[6, array(2)[source, map]]: the map header sits at offset 4.

    /// `n` distinct key credentials, delta +1 each.
    fn mir_creds_n(n: usize) -> Vec<(Credential, i64)> {
        (0..n)
            .map(|i| {
                let mut b = [0u8; 28];
                b[0] = (i / 256) as u8;
                b[1] = (i % 256) as u8;
                (Credential::VerificationKey(Hash28::from_bytes(b)), 1i64)
            })
            .collect()
    }

    fn mir_cert(n: usize) -> Certificate {
        Certificate::MoveInstantaneousRewards {
            source: MIRSource::Reserves,
            target: MIRTarget::StakeCredentials(mir_creds_n(n)),
        }
    }

    /// 23 credentials: definite map(23) header (0xb7), no break byte.
    #[test]
    fn mir_creds_map_23_entries_definite_header() {
        let enc = encode_certificate(&mir_cert(23));
        assert_eq!(&enc[..4], &[0x82, 0x06, 0x82, 0x00], "sanity: MIR prefix");
        assert_eq!(enc[4], 0xb7, "23-cred MIR map must stay definite");
        assert_ne!(*enc.last().unwrap(), 0xff);
        // 4 (prefix) + 1 (header) + 23 * (32 cred + 1 delta) = 764.
        assert_eq!(enc.len(), 764);
    }

    /// 24 credentials: indefinite map (0xbf ... 0xff), same total length as
    /// the 2-byte definite header would give.
    #[test]
    fn mir_creds_map_24_entries_indefinite() {
        let enc = encode_certificate(&mir_cert(24));
        assert_eq!(enc[4], 0xbf, "24-cred MIR map must open indefinite");
        assert_eq!(*enc.last().unwrap(), 0xff, "break byte must close the map");
        // 4 + 1 (0xbf) + 24*33 + 1 (0xff) = 798 — ties with definite.
        assert_eq!(enc.len(), 798);
    }

    /// 256 credentials: indefinite saves exactly 1 byte over the 3-byte
    /// definite header (0xb9 0x01 0x00).
    #[test]
    fn mir_creds_map_256_entries_indefinite_saves_one_byte() {
        let enc = encode_certificate(&mir_cert(256));
        assert_eq!(enc[4], 0xbf);
        assert_eq!(*enc.last().unwrap(), 0xff);
        // 4 + 1 + 256*33 + 1 = 8454; definite would be 4 + 3 + 8448 = 8455.
        assert_eq!(enc.len(), 8454, "must be 1 byte shorter than definite");
    }

    /// Decode-roundtrip: a Shelley tx carrying a MIR cert with a 24-entry
    /// (indefinite) credentials map decodes back identically through the
    /// era-appropriate dispatch. (Mainnet's first Shelley MIR certs really
    /// do use indefinite maps — the decoder already handles them; this pins
    /// the encoder now emitting the same form for > 23 entries.)
    #[test]
    fn indefinite_mir_creds_map_roundtrips_through_shelley_decoder() {
        use dugite_primitives::era::Era;
        use dugite_primitives::transaction::{TransactionBody, TransactionInput};

        let cert = mir_cert(24);
        let body = TransactionBody {
            inputs: vec![TransactionInput {
                transaction_id: zero32(),
                index: 0,
            }],
            outputs: vec![],
            fee: Lovelace(200_000),
            // ttl is required in a Shelley body (#1219).
            ttl: Some(dugite_primitives::time::SlotNo(1000)),
            certificates: vec![cert.clone()],
            ..Default::default()
        };
        let body_cbor =
            super::super::transaction::encode_transaction_body_for_era(&body, Era::Shelley);
        // Shelley standalone tx wire shape: [body, witness_set, aux] (`ShelleyTx`).
        let mut tx_cbor = vec![0x83];
        tx_cbor.extend(body_cbor);
        tx_cbor.push(0xa0); // empty witness set
        tx_cbor.push(0xf6); // no auxiliary data
        let decoded =
            crate::decode::decode_transaction(1, &tx_cbor).expect("Shelley tx must decode");
        assert_eq!(
            decoded.body.certificates.len(),
            1,
            "MIR cert must survive decode"
        );
        match &decoded.body.certificates[0] {
            Certificate::MoveInstantaneousRewards { source, target } => {
                assert_eq!(*source, MIRSource::Reserves);
                match target {
                    MIRTarget::StakeCredentials(creds) => {
                        assert_eq!(
                            creds,
                            &mir_creds_n(24),
                            "indefinite MIR credentials map must round-trip"
                        );
                    }
                    other => panic!("expected StakeCredentials, got {other:?}"),
                }
            }
            other => panic!("expected MIR cert, got {other:?}"),
        }
    }

    // ── Certificate round-trip through our OWN decoder ──
    //
    // #948 was an encoder emitting bytes its own decoder rejected, and it hid
    // because the tests asserted the encoder's (wrong) output shape instead of
    // testing the round-trip. This exercises every Conway certificate variant
    // against the real decoder so the same asymmetry cannot recur silently.
    //
    // #1023 added the two tags this test previously omitted (PoolRegistration
    // tag 3, VoteRegDeleg tag 12), so all 17 tags still valid in Conway
    // (0-4, 7-18 — tags 5/6 were REMOVED, see
    // `era_conway::tests::conway_certificate_tag5_genesis_key_delegation_rejected`
    // / `conway_certificate_tag6_mir_rejected`) are now exercised, not 15 of
    // them.

    #[test]
    fn every_conway_certificate_round_trips_through_our_own_decoder() {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::{Hash28, Hash32};
        use dugite_primitives::transaction::{Certificate, DRep};
        use dugite_primitives::value::Lovelace;

        let key = Credential::VerificationKey(Hash28::from_bytes([0x11; 28]));
        let script = Credential::Script(Hash28::from_bytes([0x22; 28]));
        let pool = Hash28::from_bytes([0x33; 28]);
        let drep_key = DRep::KeyHash(Hash28::from_bytes([0x44; 28]).to_hash32_padded());
        let drep_script = DRep::ScriptHash(Hash28::from_bytes([0x55; 28]));

        let cases: Vec<Certificate> = vec![
            Certificate::StakeRegistration(key.clone()),
            Certificate::StakeDeregistration(key.clone()),
            Certificate::ConwayStakeRegistration {
                credential: key.clone(),
                deposit: Lovelace(2_000_000),
            },
            Certificate::ConwayStakeDeregistration {
                credential: script.clone(),
                refund: Lovelace(2_000_000),
            },
            Certificate::StakeDelegation {
                credential: key.clone(),
                pool_hash: pool,
            },
            Certificate::PoolRetirement {
                pool_hash: pool,
                epoch: 42,
            },
            Certificate::RegDRep {
                credential: key.clone(),
                deposit: Lovelace(500_000_000),
                anchor: None,
            },
            Certificate::UnregDRep {
                credential: key.clone(),
                refund: Lovelace(500_000_000),
            },
            Certificate::UpdateDRep {
                credential: script.clone(),
                anchor: None,
            },
            Certificate::VoteDelegation {
                credential: key.clone(),
                drep: drep_key.clone(),
            },
            Certificate::VoteDelegation {
                credential: key.clone(),
                drep: drep_script.clone(),
            },
            Certificate::VoteDelegation {
                credential: key.clone(),
                drep: DRep::Abstain,
            },
            Certificate::VoteDelegation {
                credential: key.clone(),
                drep: DRep::NoConfidence,
            },
            Certificate::StakeVoteDelegation {
                credential: key.clone(),
                pool_hash: pool,
                drep: drep_key.clone(),
            },
            Certificate::RegStakeDeleg {
                credential: key.clone(),
                pool_hash: pool,
                deposit: Lovelace(2_000_000),
            },
            Certificate::CommitteeHotAuth {
                cold_credential: key.clone(),
                hot_credential: script.clone(),
            },
            Certificate::CommitteeColdResign {
                cold_credential: key.clone(),
                anchor: None,
            },
            Certificate::RegStakeVoteDeleg {
                credential: key.clone(),
                pool_hash: pool,
                drep: drep_key.clone(),
                deposit: Lovelace(2_000_000),
            },
            // #1023: the two tags this test previously omitted, rounding
            // out coverage to all 17 tags still valid in Conway (0-4, 7-18
            // minus the removed 5/6). Without these, "every Conway
            // certificate round-trips" was true of 15 tags, not all of them.
            Certificate::PoolRegistration(PoolParams {
                operator: pool,
                vrf_keyhash: Hash32::from_bytes([0x66; 32]),
                pledge: Lovelace(1_000_000),
                cost: Lovelace(340_000_000),
                margin: Rational {
                    numerator: 1,
                    denominator: 20,
                },
                reward_account: vec![0xe0; 29],
                pool_owners: vec![Hash28::from_bytes([0x77; 28])],
                relays: vec![],
                pool_metadata: None,
                bls_key: None,
            }),
            Certificate::VoteRegDeleg {
                credential: key.clone(),
                drep: drep_key.clone(),
                deposit: Lovelace(2_000_000),
            },
        ];

        let mut failures = Vec::new();
        for cert in &cases {
            let enc = encode_certificate(cert);
            match crate::decode::era_conway::read_conway_certificate_for_test(
                &mut crate::decode::reader::Reader::new(&enc),
            ) {
                Err(e) => failures.push(format!("{cert:?} FAILED to decode: {e}")),
                Ok(decoded) if &decoded != cert => {
                    failures.push(format!("{cert:?} round-tripped to {decoded:?}"))
                }
                Ok(_) => {}
            }
        }
        assert!(
            failures.is_empty(),
            "certificates must decode to themselves:\n  {}",
            failures.join("\n  ")
        );
        let _ = Hash32::from_bytes([0u8; 32]); // keep the import honest
    }
}
