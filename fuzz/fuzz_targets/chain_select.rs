//! Fuzz target for the chain order, `dugite_consensus::SelectView`.
//!
//! Builds the views of two chain tips from the bytes and checks what cardano-node's
//! order guarantees for every pair (`Protocol/Abstract.hs`, `Protocol/PBFT.hs`,
//! `Protocol/Praos/Common.hs` and `Cardano/CanHardFork.hs` of ouroboros-consensus).
//! Transitivity is not checked: the order against our own chain does not have it.
//!
//! Byte layout; missing bytes count as 0:
//!   Byte 0     : bit 0: the second tip has the block number of the first
//!                bit 1: the second slot is the first plus byte 1
//!   Byte 1     : slot distance (i8)
//!   Bytes 2-22 : the first tip
//!   Bytes 23-43: the second tip
//!
//! A tip:
//!   Byte 0     : era (modulo 8)
//!   Byte 1     : bit 0: a boundary block (Byron only)
//!   Bytes 2-9  : block number (u64 LE)
//!   Bytes 10-17: slot (u64 LE)
//!   Byte 18    : issuer (modulo 2)
//!   Byte 19    : issue number of the operational certificate (modulo 3)
//!   Byte 20    : VRF output (modulo 4, one of `VRF_OUTPUTS`)
//!
//! Run with: cargo +nightly fuzz run fuzz_chain_select

#![no_main]

use libfuzzer_sys::fuzz_target;
use std::cmp::Ordering;

use dugite_consensus::SelectView;
use dugite_primitives::block::{
    BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

const ERAS: [Era; 8] = [
    Era::Byron,
    Era::Shelley,
    Era::Allegra,
    Era::Mary,
    Era::Alonzo,
    Era::Babbage,
    Era::Conway,
    Era::Dijkstra,
];

/// Few outputs, so that equal ones are common. They differ in the first or in the
/// last byte only.
const VRF_OUTPUTS: [[u8; 4]; 4] = [[0, 0, 0, 0], [0, 0, 0, 1], [1, 0, 0, 0], [0xff; 4]];

struct Tip {
    era: Era,
    is_ebb: bool,
    block_no: u64,
    slot: u64,
    issuer: u8,
    issue_no: u64,
    vrf_output: [u8; 4],
}

impl Tip {
    fn read(data: &[u8], at: usize) -> Self {
        let byte = |i: usize| data.get(at + i).copied().unwrap_or(0);
        let number = |i: usize| u64::from_le_bytes(std::array::from_fn(|k| byte(i + k)));
        let era = ERAS[usize::from(byte(0)) % ERAS.len()];
        Tip {
            era,
            is_ebb: era == Era::Byron && byte(1) & 1 == 1,
            block_no: number(2),
            slot: number(10),
            issuer: byte(18) % 2,
            issue_no: u64::from(byte(19) % 3),
            vrf_output: VRF_OUTPUTS[usize::from(byte(20)) % VRF_OUTPUTS.len()],
        }
    }

    fn view(&self) -> SelectView {
        let header = BlockHeader {
            header_hash: Hash32::ZERO,
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![self.issuer; 32],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: self.vrf_output.to_vec(),
                proof: vec![],
            },
            block_number: BlockNo(self.block_no),
            slot: SlotNo(self.slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: self.issue_no,
                kes_period: 0,
                sigma: vec![],
            },
            // The order must not read it.
            protocol_version: ProtocolVersion { major: 0, minor: 0 },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            prev_nonce: None,
        };
        SelectView::of_header(self.era, &header, self.is_ebb)
    }

    fn is_byron(&self) -> bool {
        self.era == Era::Byron
    }

    fn limits_slots(&self) -> bool {
        matches!(self.era, Era::Conway | Era::Dijkstra)
    }
}

fuzz_target!(|data: &[u8]| {
    let flags = data.first().copied().unwrap_or(0);
    let distance = data.get(1).copied().unwrap_or(0) as i8;
    let a = Tip::read(data, 2);
    let mut b = Tip::read(data, 23);
    if flags & 1 != 0 {
        b.block_no = a.block_no;
    }
    if flags & 2 != 0 {
        b.slot = a.slot.saturating_add_signed(i64::from(distance));
    }

    let (va, vb) = (a.view(), b.view());
    let (a_to_b, b_to_a) = (va.prefers(&vb), vb.prefers(&va));

    assert!(
        !va.prefers(&va) && !vb.prefers(&vb),
        "preferred over itself"
    );
    assert!(!(a_to_b && b_to_a), "each is preferred over the other");
    assert_eq!(va.compare(&vb), vb.compare(&va).reverse());
    if a_to_b {
        assert_eq!(
            va.compare(&vb),
            Ordering::Less,
            "preferred but not ranked higher"
        );
    }
    if b_to_a {
        assert_eq!(
            vb.compare(&va),
            Ordering::Less,
            "preferred but not ranked higher"
        );
    }

    if a.block_no != b.block_no {
        assert_eq!(a_to_b, b.block_no > a.block_no, "the longer chain wins");
        assert_eq!(b_to_a, a.block_no > b.block_no, "the longer chain wins");
    } else if a.is_byron() && b.is_byron() {
        assert_eq!(a_to_b, b.is_ebb && !a.is_ebb, "a boundary block wins");
        assert_eq!(b_to_a, a.is_ebb && !b.is_ebb, "a boundary block wins");
    } else if a.is_byron() || b.is_byron() {
        assert!(!a_to_b && !b_to_a, "Byron and a later era: we stay");
        assert_eq!(va.compare(&vb), Ordering::Equal);
    } else if a.slot == b.slot && a.issuer == b.issuer && a.issue_no != b.issue_no {
        assert_eq!(
            a_to_b,
            b.issue_no > a.issue_no,
            "the higher issue number wins"
        );
        assert_eq!(
            b_to_a,
            a.issue_no > b.issue_no,
            "the higher issue number wins"
        );
    } else if (a.limits_slots() || b.limits_slots()) && a.slot.abs_diff(b.slot) > 5 {
        assert!(!a_to_b && !b_to_a, "more than 5 slots apart: we stay");
    } else {
        assert_eq!(a_to_b, b.vrf_output < a.vrf_output, "the lower output wins");
        assert_eq!(b_to_a, a.vrf_output < b.vrf_output, "the lower output wins");
    }
});
