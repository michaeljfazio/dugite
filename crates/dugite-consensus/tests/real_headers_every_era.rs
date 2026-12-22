//! One mainnet header of every Shelley+ era against every header check.
//!
//! `fixtures/mainnet_headers_every_era.txt` holds `<era> <slot> <epoch nonce> <header>`
//! per line. Each is the first header of an ImmutableDB chunk whose leader output is under
//! the threshold for all of the stake (which leaves out blocks of genesis delegates); the
//! chunks are 555, 855, 1155, 1875, 3375 and 6215 (Mithril mainnet snapshot), in ChainSync wire
//! form `[hfc index, #6.24(bytes)]`; the nonces are the `nonce` column of Koios
//! `epoch_params` for their epochs (225, 240, 255, 291, 366, 508).

use std::collections::HashMap;

use dugite_consensus::praos::{
    BlockIssuerInfo, ConsensusError, CryptoVerificationParams, OuroborosPraos,
};
use dugite_consensus::ValidationMode;
use dugite_primitives::block::BlockHeader;
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash32};
use dugite_serialization::decode_wire_wrapped_block_header;

/// `(era, header with its epoch nonce)`, all six eras in order.
fn real_headers() -> Vec<(&'static str, BlockHeader)> {
    let headers: Vec<_> = include_str!("fixtures/mainnet_headers_every_era.txt")
        .lines()
        .map(|line| {
            let mut fields = line.split(' ');
            let mut next = || fields.next().unwrap();
            let (era, slot, nonce) = (next(), next(), next());
            let mut header =
                decode_wire_wrapped_block_header(&hex::decode(next()).unwrap()).unwrap();
            header.epoch_nonce =
                Hash32::from_bytes(hex::decode(nonce).unwrap().try_into().unwrap());
            assert_eq!(header.slot.0.to_string(), slot, "{era}");
            (era, header)
        })
        .collect();
    let eras: Vec<_> = headers.iter().map(|(era, _)| *era).collect();
    assert_eq!(
        eras,
        ["Shelley", "Allegra", "Mary", "Alonzo", "Babbage", "Conway"]
    );
    headers
}

/// `header` through every strict entry point: `(entry point, verdict)`.
///
/// The issuer is registered with the header's own VRF key and all of the stake: the
/// real distribution is not at hand, and a slot won with a part of the stake is won with
/// all of it. A lost slot is not what this file is about.
fn judge(header: &BlockHeader) -> [(&'static str, Result<(), ConsensusError>); 4] {
    let mut praos = OuroborosPraos::new(11);
    praos.set_strict_verification(true);
    praos.set_opcert_counters(HashMap::from([(
        blake2b_224(&header.issuer_vkey),
        header.operational_cert.sequence_number,
    )]));
    let issuer = BlockIssuerInfo {
        vrf_keyhash: blake2b_256(&header.vrf_vkey),
        pool_stake: 1,
        total_active_stake: 1,
    };
    let bare = praos.validate_header(header, header.slot, ValidationMode::Full, None);
    let mut full = |mode| {
        praos.validate_header_full(header, header.slot, Some(&issuer), None, mode, None, None)
    };
    let params = CryptoVerificationParams {
        strict_verification: true,
        slots_per_kes_period: 129_600,
        max_kes_evolutions: 62,
    };
    [
        ("validate_header", bare),
        ("validate_header_full", full(ValidationMode::Full)),
        ("validate_header_full, replay", full(ValidationMode::Replay)),
        (
            "verify_header_crypto",
            OuroborosPraos::verify_header_crypto(&params, header),
        ),
    ]
}

#[test]
fn a_real_header_of_every_era_passes_every_check() {
    for (era, header) in real_headers() {
        for (entry, verdict) in judge(&header) {
            assert!(verdict.is_ok(), "{era} {entry}: {verdict:?}");
        }
    }
}

/// The same headers with a certified output emptied: refused by every entry point. TPraos
/// judges the certificate first. Praos judges the KES signature first, which the change
/// breaks, so there only the replay mode, which verifies no signature, names the output.
/// (`dugite-node`'s `vrf_output_tests` signs such headers.)
#[test]
fn a_real_header_without_its_certified_output_passes_none() {
    for (era, header) in real_headers() {
        let mut leaderless = header.clone();
        leaderless.vrf_result.output.clear();
        let mut cases = vec![(leaderless, "vrf_result.output")];
        if header.is_tpraos() {
            let mut nonceless = header.clone();
            nonceless.nonce_vrf_output.clear();
            cases.push((nonceless, "nonce_vrf_output"));
        }
        for (case, name) in cases {
            for (entry, verdict) in judge(&case) {
                let kes_first = !header.is_tpraos() && !entry.ends_with("replay");
                let expected = match &verdict {
                    Err(ConsensusError::InvalidKesSignature) => kes_first,
                    Err(ConsensusError::MalformedHeaderField {
                        field,
                        actual_len: 0,
                        ..
                    }) => !kes_first && *field == name,
                    _ => false,
                };
                assert!(expected, "{era} {name} {entry}: {verdict:?}");
            }
        }
    }
}

/// The static path judges the KES period too: with no evolutions left, the same headers
/// are refused for their period, though every signature in them is good.
#[test]
fn the_static_path_judges_the_kes_period() {
    for (era, header) in real_headers() {
        let params = CryptoVerificationParams {
            strict_verification: true,
            slots_per_kes_period: 129_600,
            max_kes_evolutions: 0,
        };
        let verdict = OuroborosPraos::verify_header_crypto(&params, &header);
        assert!(
            matches!(verdict, Err(ConsensusError::KesExpired { .. })),
            "{era}: {verdict:?}"
        );
    }
}
