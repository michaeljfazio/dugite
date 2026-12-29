//! The rules of Dijkstra's BBODY about certificates and about the version a header names.
//!
//! A Leios certificate is verified against the committee of the epoch. A block whose certificate is
//! valid must still stop the ledger before anything of it is applied, and not count as invalid: a
//! certified endorser block has transactions that this node does not have.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use dugite_crypto::leios::{
    aggregate_certificate, key_with_proof, secret_of_seed, sign, verify_certificate,
    CertificateError, Seat,
};
use dugite_ledger::state::{
    BlockValidationMode, EbAnnouncement, LedgerError, LedgerState, PoolRegistration,
    RegisteredBlsKey, StakeSnapshot,
};
use dugite_primitives::block::{
    Block, DijkstraBlockCerts, EbReferencesAnnouncement, LeiosCert, Point,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::Rational;
use dugite_primitives::value::Lovelace;

/// A real empty block.
fn empty_block() -> Block {
    let cbor = include_bytes!(
        "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131760054.cbor"
    );
    dugite_serialization::decode_block(cbor).expect("a real block")
}

fn ledger() -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 12;
    let mut ledger = LedgerState::new(params);
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger
}

fn with(leios: bool, peras: bool, flag: bool) -> Block {
    let mut block = empty_block();
    block.dijkstra = Some(Box::new(DijkstraBlockCerts {
        leios: leios.then(|| LeiosCert {
            signers: vec![0x80],
            signature: vec![0; 48],
        }),
        peras: peras.then(Vec::new),
    }));
    block.header.leios.as_mut().unwrap().contains_leios_cert = flag;
    block
}

const MODES: [BlockValidationMode; 2] = [
    BlockValidationMode::ApplyOnly,
    BlockValidationMode::ValidateAll,
];

/// Apply `block`, which must fail and change nothing.
fn refusal_by(mut ledger: LedgerState, block: &Block, mode: BlockValidationMode) -> LedgerError {
    let (era, tip) = (ledger.era, ledger.tip.clone());
    let announced = ledger.last_eb_announcement;
    let error = ledger.apply_block(block, mode).expect_err("refused");
    assert_eq!(ledger.tip, tip);
    assert_eq!(ledger.era, era);
    assert_eq!(ledger.last_eb_announcement, announced);
    error
}

fn assert_invalid(block: &Block, mode: BlockValidationMode, failure: &str) {
    assert_invalid_by(ledger(), block, mode, failure);
}

fn assert_invalid_by(ledger: LedgerState, block: &Block, mode: BlockValidationMode, failure: &str) {
    match refusal_by(ledger, block, mode) {
        LedgerError::BlockTxValidationFailed { slot, errors, .. } => {
            assert_eq!(slot, block.slot().0);
            assert!(errors.starts_with(failure), "{errors}");
        }
        other => panic!("{failure}: {other:?}"),
    }
}

/// The slots from an announcement to the first block that may certify it.
const GAP: u64 = 14;

/// The seeds of the keys of four pools with a quarter of the stake each, the last without a key.
/// Pools with equal stakes sit in the order of their ids, which are their seeds.
const VOTERS: [u8; 3] = [1, 2, 3];

/// A ledger whose tip, `gap` slots before the block of [`with`], announces an endorser block.
fn ledger_with_an_announcement(gap: u64) -> LedgerState {
    let mut ledger = ledger();
    let params = &mut ledger.epochs.protocol_params;
    let mut own = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().pparams;
    own.leios_quorum_stake_threshold = quorum(3, 4);
    params.dijkstra = Some(own);
    ledger.slot_config.slot_length = 1000;
    ledger.era = Era::Dijkstra;
    let block = empty_block();
    let slot = SlotNo(block.slot().0 - gap);
    ledger.epoch = EpochNo(ledger.epoch_of_slot(slot.0));
    ledger.tip.point = Point::Specific(slot, *block.prev_hash());
    ledger.tip.block_number = BlockNo(block.block_number().0 - 1);
    ledger.last_eb_announcement = Some(EbAnnouncement {
        announcement: EbReferencesAnnouncement {
            hash: Hash32::from_bytes([0xeb; 32]),
            size: 1_000,
        },
        issuer: Hash28::from_bytes([1; 28]),
        slot,
        header_hash: *block.prev_hash(),
        is_applied: false,
    });
    let pool = |seed: u8| {
        let id = Hash28::from_bytes([seed; 28]);
        let bls_key = VOTERS.contains(&seed).then(|| RegisteredBlsKey::Active {
            public_key: key_with_proof(&[seed; 32]).0,
            registered_in: ledger.epoch,
        });
        let registration = PoolRegistration {
            pool_id: id,
            vrf_keyhash: Hash32::from_bytes([seed; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: vec![0xe0; 29],
            owners: Vec::new(),
            relays: Vec::new(),
            metadata_url: None,
            metadata_hash: None,
            bls_key,
        };
        (id, registration)
    };
    let pools: HashMap<_, _> = [1, 2, 3, 4].map(pool).into();
    ledger.epochs.snapshots.set = Some(StakeSnapshot {
        pool_stake: pools.keys().map(|id| (*id, Lovelace(1_000))).collect(),
        pool_params: Arc::new(pools),
        leios_committee_size: 4,
        leios_max_key_age: 95,
        ..StakeSnapshot::empty(EpochNo(ledger.epoch.0 - 1))
    });
    ledger
}

fn quorum(numerator: u64, denominator: u64) -> Rational {
    Rational {
        numerator,
        denominator,
    }
}

/// A block after the tip of [`ledger_with_an_announcement`] with the votes of these seats, by the
/// seeds of their keys, on the header with this hash.
fn certifying(votes: &[(u16, u8)], header: &Hash32) -> Block {
    let vote = |(seat, seed): &(u16, u8)| {
        let secret = secret_of_seed(&[*seed; 32]);
        (*seat, sign(&secret, header.as_ref()).expect("signs"))
    };
    let votes: BTreeMap<_, _> = votes.iter().map(vote).collect();
    let mut block = with(true, false, true);
    let certs = block.dijkstra.as_mut().expect("certificates");
    certs.leios = Some(aggregate_certificate(4, &votes).expect("aggregates"));
    block
}

const ALL: [(u16, u8); 3] = [(0, 1), (1, 2), (2, 3)];

fn valid() -> Block {
    certifying(&ALL, empty_block().prev_hash())
}

#[test]
fn a_valid_certificate_without_its_endorser_block_is_no_verdict() {
    let block = valid();
    for mode in MODES {
        let error = refusal_by(ledger_with_an_announcement(GAP), &block, mode);
        assert!(
            matches!(
                error,
                LedgerError::EndorserBlockMissing { slot, endorser_block }
                    if slot == block.slot().0 && endorser_block.hash == Hash32::from_bytes([0xeb; 32])
            ),
            "{error:?}"
        );
    }
}

/// With the transactions of the endorser block applied, the block is applied like any other.
#[test]
fn a_valid_certificate_of_an_applied_endorser_block_is_accepted() {
    for mode in MODES {
        let mut ledger = ledger_with_an_announcement(GAP);
        ledger.last_eb_announcement.as_mut().unwrap().is_applied = true;
        let block = valid();
        ledger.apply_block(&block, mode).expect("applies");
        assert_eq!(ledger.tip.point.hash(), Some(block.hash()));
        assert_eq!(ledger.last_eb_announcement, None);
    }
}

/// A block that was validated before is applied again without that (`reapplyBlockLedgerResult`).
#[test]
fn a_certificate_is_not_verified_a_second_time() {
    let mut ledger = ledger_with_an_announcement(GAP);
    ledger.last_eb_announcement.as_mut().unwrap().is_applied = true;
    let block = certifying(&ALL, &Hash32::from_bytes([0xeb; 32]));
    let error = refusal_by(ledger.clone(), &block, BlockValidationMode::ValidateAll);
    assert!(error.to_string().contains("LeiosCertInvalidSignature"));
    let again = BlockValidationMode::ApplyOnly;
    ledger.apply_block(&block, again).expect("applies");
}

/// Every failure of LEIOSCERT, and what BBODY says of the announcement, whether or not the
/// endorser block is there.
#[test]
fn a_certificate_that_is_not_valid_makes_the_block_invalid() {
    let good = valid();
    let header = *empty_block().prev_hash();
    let mut signers = good.clone();
    let cert = |block: &mut Block, f: &dyn Fn(&mut LeiosCert)| {
        f(block.dijkstra.as_mut().unwrap().leios.as_mut().unwrap());
    };
    cert(&mut signers, &|c| c.signers.push(0));
    let mut without_key = good.clone();
    cert(&mut without_key, &|c| c.signers[0] |= 0x10);
    for (block, failure) in [
        (with(true, false, true), "LeiosCertInsufficientWeight"),
        (
            certifying(&ALL[..2], &header),
            "LeiosCertInsufficientWeight",
        ),
        (signers, "LeiosCertMalformedSigners"),
        (without_key, "LeiosCertSignersWithoutKey: seats [3]"),
        // The vote is on the header, not on the endorser block.
        (
            certifying(&ALL, &Hash32::from_bytes([0xeb; 32])),
            "LeiosCertInvalidSignature",
        ),
        // The vote of seat 2 is by a key that is not in the committee.
        (
            certifying(&[(0, 1), (1, 2), (2, 4)], &header),
            "LeiosCertInvalidSignature",
        ),
    ] {
        for is_applied in [false, true] {
            let mut ledger = ledger_with_an_announcement(GAP);
            ledger.last_eb_announcement.as_mut().unwrap().is_applied = is_applied;
            assert_invalid_by(ledger, &block, BlockValidationMode::ValidateAll, failure);
        }
    }
    for mode in MODES {
        let mut nothing_announced = ledger_with_an_announcement(GAP);
        nothing_announced.last_eb_announcement = None;
        let failure = "LeiosCertWithoutEbAnnouncement";
        assert_invalid_by(nothing_announced, &good, mode, failure);
        let early = ledger_with_an_announcement(GAP - 1);
        assert_invalid_by(early, &good, mode, "LeiosCertTooEarly");
        // The epoch ends between the two.
        let mut previous_epoch = ledger_with_an_announcement(GAP);
        previous_epoch.epoch_length = 1;
        previous_epoch.epoch = EpochNo(previous_epoch.epoch_of_slot(good.slot().0 - GAP));
        let failure = "LeiosCertAnnouncedInPreviousEpoch";
        assert_invalid_by(previous_epoch, &good, mode, failure);
    }
}

/// The quorum is the parameter, and the committee that of the `set` snapshot.
#[test]
fn the_quorum_and_the_committee_are_those_of_the_epoch() {
    let header = *empty_block().prev_hash();
    let two = certifying(&ALL[..2], &header);
    let mode = BlockValidationMode::ValidateAll;
    let mut half = ledger_with_an_announcement(GAP);
    let own = half.epochs.protocol_params.dijkstra.as_mut().unwrap();
    own.leios_quorum_stake_threshold = quorum(1, 2);
    let error = refusal_by(half.clone(), &two, mode);
    assert!(matches!(error, LedgerError::EndorserBlockMissing { .. }));

    // Every seat signed, and a pool without one has a quarter of the stake.
    let mut three_seats = ledger_with_an_announcement(GAP);
    let set = three_seats.epochs.snapshots.set.as_mut().unwrap();
    set.leios_committee_size = 3;
    let own = three_seats.epochs.protocol_params.dijkstra.as_mut();
    own.unwrap().leios_quorum_stake_threshold = quorum(4, 5);
    assert_invalid_by(three_seats, &valid(), mode, "LeiosCertInsufficientWeight");

    let set = half.epochs.snapshots.set.take();
    half.epochs.snapshots.mark = set.clone();
    half.epochs.snapshots.go = set;
    assert_invalid_by(half, &two, mode, "LeiosCertMalformedSigners");
}

/// A block that does not follow the tip is not judged by the tip's announcement.
#[test]
fn a_block_of_another_parent_is_not_judged() {
    let mut block = valid();
    block.header.prev_hash = Hash32::from_bytes([9; 32]);
    let mut ledger = ledger_with_an_announcement(GAP);
    ledger.last_eb_announcement = None;
    let error = refusal_by(ledger, &block, BlockValidationMode::ValidateAll);
    assert!(matches!(error, LedgerError::BlockDoesNotConnect { .. }));
}

#[test]
fn a_block_that_breaks_a_certificate_rule_is_invalid() {
    let flag = "LeiosCertBlockHeaderFlagMismatch";
    let mut with_a_transaction = with(true, false, true);
    let cbor = include_bytes!(
        "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131770082.cbor"
    );
    let other = dugite_serialization::decode_block(cbor).expect("a real block");
    assert!(!other.transactions.is_empty(), "control");
    with_a_transaction.transactions = other.transactions;
    for (block, failure) in [
        (with(true, false, false), flag),
        (with(false, false, true), flag),
        (with(false, true, false), "PerasCertValidationFailed"),
        (with(true, true, true), "PerasCertValidationFailed"),
        (with_a_transaction, "LeiosCertBlockBodyHasTxs"),
    ] {
        for mode in MODES {
            assert_invalid(&block, mode, failure);
        }
    }
}

/// The version a header names is the highest its maker supports. Above the chain's it is right.
#[test]
fn a_header_that_names_an_earlier_version_is_refused() {
    let named = |major| {
        let mut block = empty_block();
        block.header.protocol_version.major = major;
        block
    };
    let mode = BlockValidationMode::ValidateAll;
    assert_invalid(&named(11), mode, "HeaderProtVerTooLow");
    for major in [12, 13] {
        ledger()
            .apply_block(&named(major), mode)
            .unwrap_or_else(|e| panic!("version {major}: {e}"));
    }
}

#[test]
fn a_block_without_one_is_applied() {
    let mut ledger = ledger();
    let block = with(false, false, false);
    ledger
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("applies");
    assert_eq!(ledger.era, Era::Dijkstra);
    assert_eq!(ledger.tip.point.hash(), Some(block.hash()));
}

/// Three cardano-node 12.0.1 pools of equal stake, on a network of their own, voted on endorser
/// blocks and certified them. Their certificates are valid here, over the hash of the block before
/// and over nothing else.
#[test]
fn certificates_of_cardano_node_are_valid() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/leios_certificates_12_0_1.json")).unwrap();
    let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
    let seats = file["committee"].as_array().unwrap().iter();
    let keys: Vec<Vec<u8>> = seats.map(|seat| bytes(&seat["key"])).collect();
    let committee: Vec<_> = keys
        .iter()
        .map(|key| Seat {
            stake: 1,
            public_key: Some(key),
        })
        .collect();
    let quorum = Rational {
        numerator: 3,
        denominator: 4,
    };
    let pairs = file["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 3);
    for pair in pairs {
        let [announcing, certifying] = ["announcing", "certifying"]
            .map(|name| dugite_serialization::decode_block(&bytes(&pair[name])).unwrap());
        assert_eq!(certifying.header.prev_hash, *announcing.hash());
        let certs = certifying.dijkstra.as_ref().unwrap();
        let cert = certs.leios.as_ref().unwrap();
        assert_eq!(cert.signers, [0b1110_0000], "every seat signed");
        let verify = |message: &Hash32, cert: &LeiosCert| {
            verify_certificate(&committee, 3, &quorum, message.as_ref(), cert)
        };
        verify(announcing.hash(), cert).expect("valid");
        assert_eq!(
            verify(certifying.hash(), cert),
            Err(CertificateError::InvalidSignature)
        );
        let mut two = cert.clone();
        two.signers = vec![0b1100_0000];
        assert!(matches!(
            verify(announcing.hash(), &two),
            Err(CertificateError::InsufficientWeight { .. })
        ));
    }
}
