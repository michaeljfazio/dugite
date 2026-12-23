//! The chain order: which of two chains is preferred, judged by their tips.
//!
//! This is cardano-node 11.2.4's order (ouroboros-consensus 5.5.0.0). Chain
//! selection, the choice at a restart and BlockFetch, which asks a peer only for a
//! chain that is preferred over ours, ask [`SelectView::prefers`] or
//! [`SelectView::compare`]; nothing else in dugite may compare tips by rules of its
//! own.
//!
//! Every era compares the block number first (`Protocol/Abstract.hs`, `SelectView`:
//! "First compare block numbers, then compare the 'TiebreakerView'"). The era
//! decides only how chains of EQUAL length compare:
//!
//! - Byron with Byron: a tip that is an epoch boundary block wins, because such a
//!   block repeats the number of the block before it (`Protocol/PBFT.hs`,
//!   `PBftTiebreakerView`).
//! - Byron with any later era: no preference (`Cardano/CanHardFork.hs`,
//!   `hardForkChainSel`: `NoTiebreakerAcrossEras`).
//! - Two later eras, the same or not: `comparePraos` (`Protocol/Praos/Common.hs`)
//!   under the configuration of the LATER of the two eras
//!   (`HardFork/Combinator/Protocol/ChainSel.hs`, `SameTiebreakerAcrossEras`).
//!
//! The era is the one in the block's or header's ENVELOPE. It is never derived from
//! the protocol version in the header, which the producer sets as it likes.

use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::era::Era;
use dugite_primitives::time::{BlockNo, SlotNo};
use std::cmp::Ordering;

/// `RestrictedVRFTiebreaker 5` (`Shelley/Ledger/Config.hs`): from Conway on, the
/// VRF outputs of two tips count only if their slots are at most this far apart.
const VRF_TIEBREAKER_SLOTS: u64 = 5;

/// What the chain order reads from the tip of a chain (`SelectView`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectView {
    block_no: BlockNo,
    tiebreaker: TiebreakerView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TiebreakerView {
    /// `PBftTiebreakerView`.
    Byron { is_ebb: bool },
    /// `PraosTiebreakerView`, and whether the era restricts the VRF comparison.
    Praos {
        restricted_vrf: bool,
        slot: SlotNo,
        issuer: Vec<u8>,
        issue_no: u64,
        vrf_output: Vec<u8>,
    },
}

impl SelectView {
    /// The view of a decoded block.
    pub fn of_block(block: &Block) -> Self {
        // A Byron main block always carries its `byron` part, a boundary block
        // never does.
        let is_ebb = block.era == Era::Byron && block.byron.is_none();
        Self::of_header(block.era, &block.header, is_ebb)
    }

    /// The view of a header received on its own. `era` and `is_ebb` come from the
    /// envelope around the header; `is_ebb` matters for Byron only.
    pub fn of_header(era: Era, header: &BlockHeader, is_ebb: bool) -> Self {
        let restricted_vrf = match era {
            Era::Byron => return Self::of_byron(header.block_number, is_ebb),
            Era::Shelley | Era::Allegra | Era::Mary | Era::Alonzo | Era::Babbage => false,
            Era::Conway | Era::Dijkstra => true,
        };
        SelectView {
            block_no: header.block_number,
            tiebreaker: TiebreakerView::Praos {
                restricted_vrf,
                slot: header.slot,
                issuer: header.issuer_vkey.clone(),
                issue_no: header.operational_cert.sequence_number,
                vrf_output: header.vrf_result.output.clone(),
            },
        }
    }

    /// The view of a Byron tip: no more of its header counts.
    pub fn of_byron(block_no: BlockNo, is_ebb: bool) -> Self {
        SelectView {
            block_no,
            tiebreaker: TiebreakerView::Byron { is_ebb },
        }
    }

    pub fn block_no(&self) -> BlockNo {
        self.block_no
    }

    /// Whether a node whose chain ends in `self` switches to a chain that ends in
    /// `candidate` (`preferCandidate`). An equally good chain is not preferred.
    ///
    /// Not transitive, because of the restricted VRF comparison: use
    /// [`Self::compare`] to rank several candidates.
    pub fn prefers(&self, candidate: &SelectView) -> bool {
        self.order(candidate, true) == Ordering::Less
    }

    /// Rank two chains, neither of which is the current one (Haskell's `Ord`, as
    /// `compareAnchoredFragments` uses it): `Less` if `other` is the better chain.
    /// The VRF outputs are compared at any slot distance.
    pub fn compare(&self, other: &SelectView) -> Ordering {
        self.order(other, false)
    }

    fn order(&self, other: &SelectView, preferring: bool) -> Ordering {
        self.block_no
            .0
            .cmp(&other.block_no.0)
            .then_with(|| self.tiebreaker.order(&other.tiebreaker, preferring))
    }
}

impl TiebreakerView {
    fn order(&self, other: &TiebreakerView, preferring: bool) -> Ordering {
        match (self, other) {
            (TiebreakerView::Byron { is_ebb: ours }, TiebreakerView::Byron { is_ebb: theirs }) => {
                ours.cmp(theirs)
            }
            (
                TiebreakerView::Praos {
                    restricted_vrf: our_restricted,
                    slot: our_slot,
                    issuer: our_issuer,
                    issue_no: our_issue_no,
                    vrf_output: our_vrf,
                },
                TiebreakerView::Praos {
                    restricted_vrf: their_restricted,
                    slot: their_slot,
                    issuer: their_issuer,
                    issue_no: their_issue_no,
                    vrf_output: their_vrf,
                },
            ) => {
                // `comparePraos`. The issue numbers count only for one issuer in
                // one slot; if they are equal the VRF outputs still decide.
                let issue_no = if our_slot == their_slot && our_issuer == their_issuer {
                    our_issue_no.cmp(their_issue_no)
                } else {
                    Ordering::Equal
                };
                // The later era is the restricted one if either is.
                let restricted = preferring && (*our_restricted || *their_restricted);
                let vrf_armed =
                    !restricted || our_slot.0.abs_diff(their_slot.0) <= VRF_TIEBREAKER_SLOTS;
                issue_no.then_with(|| {
                    if vrf_armed {
                        // The lower output is the better one.
                        their_vrf.cmp(our_vrf)
                    } else {
                        Ordering::Equal
                    }
                })
            }
            (TiebreakerView::Byron { .. }, TiebreakerView::Praos { .. })
            | (TiebreakerView::Praos { .. }, TiebreakerView::Byron { .. }) => Ordering::Equal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::block::{HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput};
    use dugite_primitives::hash::Hash32;

    const SHELLEY_BASED: [Era; 7] = [
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
        Era::Conway,
        Era::Dijkstra,
    ];

    fn restricts(era: Era) -> bool {
        matches!(era, Era::Conway | Era::Dijkstra)
    }

    /// A tip whose header states major version 0: the version must not matter.
    fn tip(era: Era, no: u64, slot: u64, pool: u8, issue_no: u64, vrf: &[u8]) -> SelectView {
        let header = BlockHeader {
            header_hash: Hash32::ZERO,
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![pool; 32],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vrf.to_vec(),
                proof: vec![],
            },
            block_number: BlockNo(no),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: issue_no,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion { major: 0, minor: 0 },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            prev_nonce: None,
        };
        SelectView::of_header(era, &header, false)
    }

    fn byron(no: u64, is_ebb: bool) -> SelectView {
        SelectView::of_byron(BlockNo(no), is_ebb)
    }

    fn assert_better(better: &SelectView, worse: &SelectView) {
        assert!(worse.prefers(better), "{worse:?} -> {better:?}");
        assert!(!better.prefers(worse), "{better:?} -> {worse:?}");
        assert_eq!(worse.compare(better), Ordering::Less);
        assert_eq!(better.compare(worse), Ordering::Greater);
    }

    fn assert_equally_good(a: &SelectView, b: &SelectView) {
        assert!(!a.prefers(b) && !b.prefers(a), "{a:?} / {b:?}");
        assert_eq!(a.compare(b), Ordering::Equal);
        assert_eq!(b.compare(a), Ordering::Equal);
    }

    /// The block number decides first between any two eras, however few slots the
    /// shorter chain needed and whatever its VRF output.
    #[test]
    fn the_longer_chain_wins_in_and_across_all_eras() {
        let mut eras = vec![None];
        eras.extend(SHELLEY_BASED.map(Some));
        let at = |era: Option<Era>, no, slot, vrf: u8| match era {
            None => byron(no, vrf == 0),
            Some(e) => tip(e, no, slot, 1, 9, &[vrf]),
        };
        for longer in &eras {
            for shorter in &eras {
                assert_better(&at(*longer, 8, 9000, 0xff), &at(*shorter, 7, 7, 0));
            }
        }
    }

    #[test]
    fn a_byron_boundary_block_beats_a_main_block_of_the_same_number() {
        assert_better(&byron(5, true), &byron(5, false));
        assert_equally_good(&byron(5, true), &byron(5, true));
        assert_equally_good(&byron(5, false), &byron(5, false));
    }

    #[test]
    fn byron_and_a_later_era_have_no_preference_at_equal_length() {
        for era in SHELLEY_BASED {
            for is_ebb in [false, true] {
                assert_equally_good(&byron(5, is_ebb), &tip(era, 5, 100, 1, 1, &[0]));
            }
        }
    }

    /// The lower output wins at any distance before Conway, up to 5 slots when
    /// either side is Conway or later; as a ranking it wins at any distance.
    #[test]
    fn the_lower_vrf_output_wins_within_the_window_of_the_later_era() {
        for ours in SHELLEY_BASED {
            for theirs in SHELLEY_BASED {
                for distance in [0u64, 1, 5, 6, 1000] {
                    for (our_slot, their_slot) in [(5000, 5000 + distance), (5000 + distance, 5000)]
                    {
                        let a = tip(ours, 5, our_slot, 1, 1, &[7, 1]);
                        let b = tip(theirs, 5, their_slot, 2, 1, &[7, 0]);
                        let armed = distance <= 5 || !(restricts(ours) || restricts(theirs));
                        assert_eq!(a.prefers(&b), armed, "{ours:?} {theirs:?} {distance}");
                        assert!(!b.prefers(&a));
                        assert_eq!(a.compare(&b), Ordering::Less);
                        assert_eq!(b.compare(&a), Ordering::Greater);
                    }
                }
            }
        }
    }

    #[test]
    fn equal_vrf_outputs_are_equally_good() {
        for era in SHELLEY_BASED {
            assert_equally_good(&tip(era, 5, 10, 1, 1, &[3]), &tip(era, 5, 11, 2, 9, &[3]));
        }
    }

    #[test]
    fn the_higher_issue_number_wins_for_one_issuer_in_one_slot() {
        for era in SHELLEY_BASED {
            // The better certificate wins against a lower VRF output.
            assert_better(&tip(era, 5, 10, 1, 4, &[9]), &tip(era, 5, 10, 1, 3, &[1]));
        }
    }

    #[test]
    fn issue_numbers_do_not_count_for_another_issuer_or_slot() {
        for era in SHELLEY_BASED {
            let low_vrf = tip(era, 5, 10, 1, 3, &[1]);
            assert_better(&low_vrf, &tip(era, 5, 10, 2, 4, &[9]));
            assert_better(&low_vrf, &tip(era, 5, 11, 1, 4, &[9]));
        }
    }

    /// `comparePraos`, case `(True, EQ, True, _)`: with equal issue numbers the VRF
    /// output still decides.
    #[test]
    fn equal_issue_numbers_leave_the_choice_to_the_vrf_output() {
        for era in SHELLEY_BASED {
            assert_better(&tip(era, 5, 10, 1, 3, &[1]), &tip(era, 5, 10, 1, 3, &[9]));
            assert_equally_good(&tip(era, 5, 10, 1, 3, &[1]), &tip(era, 5, 10, 1, 3, &[1]));
        }
    }

    /// The view of a real block of each header format holds the fields Haskell reads,
    /// through every decoder. The expected values were read from the fixture's CBOR by
    /// hand, not by the decoder under test.
    ///
    /// TPraos (Shelley to Alonzo) has two VRF results in the header body, the nonce one
    /// at index 5 and the leader one at index 6, and the tiebreaker is the LEADER one:
    /// `pTieBreakVRFValue = certifiedOutput . SL.bheaderL . SL.bhbody`
    /// (`Shelley/Protocol/TPraos.hs` L139). Praos has one:
    /// `pTieBreakVRFValue = certifiedOutput . hbVrfRes . headerBody`
    /// (`Shelley/Protocol/Praos.hs` L142), the raw output and no value derived from it.
    /// The issue number is the second field of the operational certificate.
    #[test]
    fn the_view_of_a_real_block_reads_the_leader_vrf_and_the_issue_number() {
        use dugite_serialization as ser;
        type Decode = fn(&[u8]) -> Block;
        let decoders: [(&str, Decode); 4] = [
            ("full", |b| ser::decode_block(b).unwrap()),
            ("minimal", |b| ser::decode_block_minimal(b).unwrap()),
            ("full, epoch length", |b| {
                ser::decode_block_with_byron_epoch_length(b, 21600).unwrap()
            }),
            ("minimal, epoch length", |b| {
                ser::decode_block_minimal_with_byron_epoch_length(b, 21600).unwrap()
            }),
        ];
        struct Want {
            file: &'static str,
            era: Era,
            block_no: u64,
            slot: u64,
            issuer: &'static str,
            issue_no: u64,
            vrf_output: &'static str,
            /// The other VRF output of a TPraos header, which must NOT be the tiebreaker.
            nonce_vrf_output: Option<&'static str>,
        }
        let wanted = [
            Want {
                file: "shelley_indef_txbodies_block.cbor",
                era: Era::Shelley,
                block_no: 4_813_942,
                slot: 11_036_816,
                issuer: "0e4a69e3af1e8edaa0cb75f3cf1856e4c27cdc739b0218a8fd5ab1a9a3e575ee",
                issue_no: 0,
                vrf_output: "000798d07c22a5db2e2d9ff05345ded10156dfaf214217a2ab74dd17a7976a3d\
                             ec9db648ac8ec412f2671d39556597b4606da01aa1dfbe8d3183f0b9834ec554",
                nonce_vrf_output: Some(
                    "49a52265a74f3226c9f4fadad9cbf37ab64c393d0868ca4901e2e40bea111e35\
                     26d2568b2a59fbb0fe607969187217106254e3d20d007837955d6565fc988bbb",
                ),
            },
            Want {
                file: "babbage_indef_tx_bodies_block33760.cbor",
                era: Era::Babbage,
                block_no: 33_760,
                slot: 678_345,
                issuer: "ea57c6a09d6aa733d8fc16781253d92c60c99730565a58afc2a0c657a25e0c9d",
                issue_no: 0,
                vrf_output: "c3bdb24a30730c61fa865e8305e3f96ebe929d59d15c0e9a34f26ea0b8b58ebc\
                             04a65dee714c5a062aa07257ca3c93b2f2dda45e5d7d229d443f5d8306b366e8",
                nonce_vrf_output: None,
            },
            // The only fixture with an issue number other than 0.
            Want {
                file: "conway_indef_bignum_via_read_bigint_block_70806465.cbor",
                era: Era::Conway,
                block_no: 2_695_011,
                slot: 70_806_465,
                issuer: "52ad1bd7807fec16e2ce7dc3de633b256a7f5bdc26e19ebcaa0dc832998ce3ba",
                issue_no: 5,
                vrf_output: "af03e4dcab6cb79cdcd1f7f0cd4409d01705c129834bc30133fad875faaaad69\
                             bff49236cae161406b66d6423f64c900622d6cfdbe3a9f65a04cdf2bf3c7865b",
                nonce_vrf_output: None,
            },
        ];
        for want in wanted {
            let path = format!(
                "{}/../dugite-serialization/tests/fixtures/{}",
                env!("CARGO_MANIFEST_DIR"),
                want.file
            );
            let bytes = std::fs::read(path).unwrap();
            let vrf_output = hex::decode(want.vrf_output).unwrap();
            assert_eq!(vrf_output.len(), 64);
            let expected = SelectView {
                block_no: BlockNo(want.block_no),
                tiebreaker: TiebreakerView::Praos {
                    restricted_vrf: restricts(want.era),
                    slot: SlotNo(want.slot),
                    issuer: hex::decode(want.issuer).unwrap(),
                    issue_no: want.issue_no,
                    vrf_output: vrf_output.clone(),
                },
            };
            for (name, decode) in decoders {
                let block = decode(&bytes);
                assert_eq!(block.era, want.era, "{} {name}", want.file);
                assert_eq!(
                    SelectView::of_block(&block),
                    expected,
                    "{} {name}",
                    want.file
                );
                if let Some(nonce) = want.nonce_vrf_output {
                    let nonce = hex::decode(nonce).unwrap();
                    assert_ne!(nonce, vrf_output);
                    assert_eq!(block.header.vrf_result.output, vrf_output);
                }
            }
        }
    }

    /// Every way a Byron block is decoded tells a main block from a boundary block:
    /// a main block taken for a boundary block would win every tie.
    #[test]
    fn every_byron_decoder_tells_main_blocks_from_boundary_blocks() {
        use dugite_serialization as ser;
        type Decode = fn(&[u8]) -> Block;
        let decoders: [(&str, Decode); 4] = [
            ("full", |b| ser::decode_block(b).unwrap()),
            ("minimal", |b| ser::decode_block_minimal(b).unwrap()),
            ("full, epoch length", |b| {
                ser::decode_block_with_byron_epoch_length(b, 21600).unwrap()
            }),
            ("minimal, epoch length", |b| {
                ser::decode_block_minimal_with_byron_epoch_length(b, 21600).unwrap()
            }),
        ];
        let mut main_blocks = 0;
        for n in 1..=7 {
            let path = format!(
                "{}/../dugite-serialization/tests/fixtures/byron_blocks/pallas_byron{n}.hex",
                env!("CARGO_MANIFEST_DIR")
            );
            let main = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
            for (name, decode) in decoders {
                let block = decode(&main);
                assert_eq!(block.era, Era::Byron);
                let no = block.header.block_number.0;
                assert_eq!(SelectView::of_block(&block), byron(no, false), "{n} {name}");
                main_blocks += 1;
            }
        }
        assert_eq!(main_blocks, 28);

        // [0, [[magic, prev, proof, [epoch, [number]], [{}]], [], [{}]]]
        let mut boundary = vec![0x82, 0x00, 0x83, 0x85, 0x01, 0x58, 0x20];
        boundary.extend([0x11; 32]);
        boundary.extend([0x58, 0x20]);
        boundary.extend([0x22; 32]);
        boundary.extend([0x82, 0x03, 0x81, 0x18, 0x63, 0x81, 0xa0, 0x80, 0x81, 0xa0]);
        for (name, decode) in decoders {
            assert_eq!(
                SelectView::of_block(&decode(&boundary)),
                byron(99, true),
                "{name}"
            );
        }
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        /// Small ranges, so that ties on every key are common.
        fn arb_tip() -> impl Strategy<Value = SelectView> {
            (0usize..7, 0u64..3, 0u64..20, 0u8..3, 0u64..3, 0u8..4).prop_map(
                |(era, no, slot, pool, n, vrf)| tip(SHELLEY_BASED[era], no, slot, pool, n, &[vrf]),
            )
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2000))]

            /// `compare` ranks both ways round alike, a preferred candidate also
            /// ranks higher (Haskell's "Consistency with Ord"), and no two chains
            /// are each preferred over the other.
            #[test]
            fn preferring_and_ranking_agree(a in arb_tip(), b in arb_tip()) {
                prop_assert_eq!(a.compare(&b), b.compare(&a).reverse());
                if a.prefers(&b) {
                    prop_assert_eq!(a.compare(&b), Ordering::Less);
                    prop_assert!(!b.prefers(&a));
                }
                if a.block_no() < b.block_no() {
                    prop_assert!(a.prefers(&b));
                }
            }
        }
    }
}
