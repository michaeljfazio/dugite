//! The Leios rules for a Dijkstra block that concern its header, and its header against its body
//! (ouroboros-consensus and cardano-ledger of cardano-node 12.0.1).

use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::leios::{Certifiable, LeiosHeaderLimits};

use crate::praos::{validate_block_body_hash, ConsensusError};

/// `leiosContextFreeHeaderChecks` (`Protocol/PolyPraos.hs:745-763`): what a header may announce,
/// whatever its predecessor is. A header of an earlier era has nothing to check.
pub fn check_leios_announcement(
    header: &BlockHeader,
    limits: Option<&LeiosHeaderLimits>,
) -> Result<(), ConsensusError> {
    let Some(leios) = header.leios.as_deref() else {
        return Ok(());
    };
    let limits = limits.ok_or(ConsensusError::LeiosParametersUnknown)?;
    match leios.eb_announcement {
        Some(announced) if announced.size > limits.max_eb_references_size => {
            Err(ConsensusError::LeiosEbTooBig {
                announced: announced.size,
                max: limits.max_eb_references_size,
            })
        }
        _ => Ok(()),
    }
}

/// `leiosHeaderChecks` (`Protocol/PolyPraos.hs:856-896`), which `updateChainDepState` runs before
/// the KES and VRF checks. A header of an earlier era has nothing to check.
///
/// `certifiable` is by the header's predecessor. When it is not known, a header with the
/// certificate flag passes: nothing is wrong with it as far as this node can tell.
pub fn check_leios_header(
    header: &BlockHeader,
    limits: Option<&LeiosHeaderLimits>,
    certifiable: Certifiable,
) -> Result<(), ConsensusError> {
    check_leios_announcement(header, limits)?;
    let (Some(leios), Some(limits)) = (header.leios.as_deref(), limits) else {
        return Ok(());
    };
    if !leios.contains_leios_cert {
        return Ok(());
    }
    match certifiable {
        Certifiable::Nothing { why, predecessor } => {
            Err(ConsensusError::LeiosCertWithoutAnnouncement {
                why,
                predecessor: predecessor.map(|s| s.0),
                slot: header.slot.0,
            })
        }
        Certifiable::AnnouncedAt(announced) => {
            let earliest = limits.earliest_certification(announced);
            if header.slot < earliest {
                return Err(ConsensusError::LeiosCertTooYoung {
                    announced: announced.0,
                    slot: header.slot.0,
                    earliest: earliest.0,
                });
            }
            Ok(())
        }
    }
}

/// `blockMatchesHeader` (`Shelley/Ledger/Block.hs:236-248`) for a block from Shelley on: the
/// body has the hash that its header names, a certificate exactly when the header says so, and
/// never a certificate and transactions. `raw_block_cbor` are the bytes `block` was decoded from.
///
/// The header is not to blame for a failure, and neither is its hash: another copy of the block
/// may have the right body.
pub fn block_matches_header(block: &Block, raw_block_cbor: &[u8]) -> Result<(), ConsensusError> {
    validate_block_body_hash(&block.header, raw_block_cbor)?;
    let header = block.header.leios.as_deref();
    let header = header.is_some_and(|l| l.contains_leios_cert);
    let body = block.dijkstra.as_deref().is_some_and(|c| c.leios.is_some());
    if header != body {
        return Err(ConsensusError::LeiosCertFlagMismatch { header, body });
    }
    if body && !block.transactions.is_empty() {
        return Err(ConsensusError::LeiosCertWithTransactions {
            transactions: block.transactions.len(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::block::{DijkstraBlockCerts, EbReferencesAnnouncement, LeiosCert};
    use dugite_primitives::hash::{blake2b_256, Hash32};
    use dugite_primitives::leios::WhyNotCertifiable;
    use dugite_primitives::time::SlotNo;

    fn real(cbor: &[u8]) -> Block {
        dugite_serialization::decode_block(cbor).expect("a real block")
    }

    fn empty() -> Block {
        real(include_bytes!(
            "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131760054.cbor"
        ))
    }

    const LIMITS: LeiosHeaderLimits = LeiosHeaderLimits {
        max_eb_references_size: 40_000,
        certification_gap: 14,
    };

    const NOTHING: Certifiable = Certifiable::Nothing {
        why: WhyNotCertifiable::NothingAnnounced,
        predecessor: None,
    };

    fn header(slot: u64, cert: bool, announced: Option<u32>) -> BlockHeader {
        let mut header = empty().header;
        header.slot = SlotNo(slot);
        let leios = header.leios.as_mut().unwrap();
        leios.contains_leios_cert = cert;
        leios.eb_announcement = announced.map(|size| EbReferencesAnnouncement {
            hash: Hash32::ZERO,
            size,
        });
        header
    }

    #[test]
    fn an_announcement_is_at_most_as_large_as_the_parameter() {
        let check = |size| check_leios_header(&header(9, false, size), Some(&LIMITS), NOTHING);
        assert!(check(None).is_ok());
        assert!(check(Some(40_000)).is_ok());
        assert!(matches!(
            check(Some(40_001)),
            Err(ConsensusError::LeiosEbTooBig {
                announced: 40_001,
                max: 40_000
            })
        ));
    }

    #[test]
    fn a_certificate_needs_an_announcement_that_is_old_enough() {
        let check = |slot, by| check_leios_header(&header(slot, true, None), Some(&LIMITS), by);
        let announced = Certifiable::AnnouncedAt(SlotNo(100));
        assert!(check(114, announced).is_ok());
        assert!(matches!(
            check(113, announced),
            Err(ConsensusError::LeiosCertTooYoung {
                announced: 100,
                slot: 113,
                earliest: 114
            })
        ));
        for why in [
            WhyNotCertifiable::NothingAnnounced,
            WhyNotCertifiable::AnnouncedInPreviousEpoch,
        ] {
            let nothing = Certifiable::Nothing {
                why,
                predecessor: None,
            };
            assert!(matches!(
                check(500, nothing),
                Err(ConsensusError::LeiosCertWithoutAnnouncement { why: w, .. }) if w == why
            ));
            // Without the flag there is nothing to certify.
            assert!(check_leios_header(&header(500, false, None), Some(&LIMITS), nothing).is_ok());
        }
    }

    #[test]
    fn only_a_dijkstra_header_needs_the_parameters() {
        let h = header(9, false, None);
        assert!(matches!(
            check_leios_header(&h, None, NOTHING),
            Err(ConsensusError::LeiosParametersUnknown)
        ));
        let conway = real(include_bytes!(
            "../../dugite-serialization/tests/fixtures/dijkstra/conway_131759954.cbor"
        ));
        assert!(check_leios_header(&conway.header, None, NOTHING).is_ok());
    }

    /// The bytes and the decoded form of `block` with another flag and body, bound by its hash.
    fn bound(mut block: Block, flag: bool, cert: bool) -> (Block, Vec<u8>) {
        let certs = DijkstraBlockCerts {
            leios: cert.then(|| LeiosCert {
                signers: vec![0x80],
                signature: vec![0; 48],
            }),
            peras: None,
        };
        let body = dugite_serialization::encode_dijkstra_block_body(&block.transactions, &certs);
        block.dijkstra = Some(Box::new(certs));
        block.header.body_hash = blake2b_256(&body);
        block.header.leios = None;
        block.header = dugite_serialization::into_dijkstra_header(block.header, flag, None);
        let signature = block.header.kes_signature.clone();
        let raw = dugite_serialization::encode_block(&block, &signature);
        (block, raw)
    }

    #[test]
    fn a_block_matches_its_header() {
        let with_txs = real(include_bytes!(
            "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131770082.cbor"
        ));
        let check = |block: &Block, flag, cert| {
            let (block, raw) = bound(block.clone(), flag, cert);
            block_matches_header(&block, &raw)
        };
        for block in [&empty(), &with_txs] {
            check(block, false, false).expect("no certificate");
            for flag in [true, false] {
                assert!(matches!(
                    check(block, flag, !flag),
                    Err(ConsensusError::LeiosCertFlagMismatch { header, body })
                        if header == flag && body != flag
                ));
            }
        }
        check(&empty(), true, true).expect("a certificate alone");
        assert!(matches!(
            check(&with_txs, true, true),
            Err(ConsensusError::LeiosCertWithTransactions { transactions })
                if transactions == with_txs.transactions.len()
        ));
        let (block, _) = bound(empty(), false, false);
        let (_, other) = bound(with_txs, false, false);
        assert!(matches!(
            block_matches_header(&block, &other),
            Err(ConsensusError::BodyHashMismatch { .. })
        ));
    }
}
