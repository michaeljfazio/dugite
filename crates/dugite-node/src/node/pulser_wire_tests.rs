//! `cgsDRepPulsingState` and `RatifyState` on the wire: only what the last epoch
//! boundary froze.
//!
//! `finishDRepPulser` (cardano-ledger 8af7a3a915a28ddfb091948dadc90b5609376a07,
//! `Conway/Governance/DRepPulser.hs` L382-399) builds both halves from the pulser's own
//! fields, so nothing that happens during the epoch can show in them. Each test puts a
//! ledger into a real node (`era_tag_tests::Harness`), refreshes the query snapshot with
//! `update_query_state` and asks through `handle_query_cbor`.

use super::era_tag_tests::Harness;
use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
use crate::node::n2c_query::QueryResult;
use dugite_ledger::state::test_fixtures::populated_ledger_state;
use dugite_ledger::LedgerState;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{Anchor, GovActionId, Vote, Voter, VotingProcedure};
use dugite_primitives::value::Lovelace;
use minicbor::Decoder;
use std::sync::Arc;

const GET_GOV_STATE: u8 = 24;
const GET_RATIFY_STATE: u8 = 32;
const DEBUG_NEW_EPOCH_STATE: u8 = 12;

/// The node's reply to the Conway query `[tag]` when its ledger is `ledger`.
async fn ask(ledger: LedgerState, tag: u8) -> Vec<u8> {
    let h = Harness::new(10).await;
    *h.node.ledger_state.write().await = ledger;
    h.node.update_query_state().await;
    // `[3, [0, [0, [6, [tag]]]]]`: `MsgQuery (BlockQuery (QueryIfCurrent _))`, Conway.
    let mut query = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81];
    minicbor::encode(tag, &mut query).unwrap();
    let result = h.node.query_handler.read().await.handle_query_cbor(&query);
    assert!(
        !matches!(result, QueryResult::Error(_)),
        "refused: {result:?}"
    );
    strip_wrappers_for_test(&encode_query_result(&result))
}

/// The element of `cbor` reached by indexing nested arrays with `path`.
fn at<'a>(cbor: &'a [u8], path: &[usize]) -> &'a [u8] {
    let mut d = Decoder::new(cbor);
    for index in path {
        d.array().unwrap();
        for _ in 0..*index {
            d.skip().unwrap();
        }
    }
    let start = d.position();
    d.skip().unwrap();
    &cbor[start..d.position()]
}

/// One entry of a `Map (Credential r) v`: `((tag, hash), v's bytes)`.
type CredentialEntry = ((u8, Vec<u8>), Vec<u8>);

fn credential_map(cbor: &[u8]) -> Vec<CredentialEntry> {
    let mut d = Decoder::new(cbor);
    let n = d.map().unwrap().expect("a small map is definite");
    (0..n)
        .map(|_| {
            d.array().unwrap();
            let credential = (d.u8().unwrap(), d.bytes().unwrap().to_vec());
            let start = d.position();
            d.skip().unwrap();
            (credential, cbor[start..d.position()].to_vec())
        })
        .collect()
}

fn gid(byte: u8) -> GovActionId {
    GovActionId {
        transaction_id: Hash32::from_bytes([byte; 32]),
        action_index: 0,
    }
}

/// `StrictMaybe GovActionId` holding `[gid(byte), 0]`.
fn just_gid(byte: u8) -> Vec<u8> {
    let mut want = vec![0x81, 0x82, 0x58, 0x20];
    want.extend([byte; 32]);
    want.push(0x00);
    want
}

/// `populated_ledger_state` before the reward pulser has started. The fixture's own
/// pending reward update does not follow from its reserves, and completing one for a
/// query asserts that it does.
fn populated() -> LedgerState {
    let mut ls = populated_ledger_state();
    ls.epochs.rupd_pulser_started = false;
    ls.epochs.rupd_monetary = None;
    ls.epochs.rupd_addrs_rew = None;
    ls.epochs.rupd_snapshot = None;
    ls
}

/// The fixture, whose pulser differs from its live state in every term, with a plan that
/// enacts one of its own frozen proposals.
fn ledger_with_a_plan() -> LedgerState {
    let mut ls = populated();
    let gov = Arc::make_mut(&mut ls.gov.governance);
    let pulser = gov.drep_pulsing_state.as_mut().unwrap();
    assert!(pulser.snapshot.proposals.contains_key(&gid(0x5a)));
    pulser.ratify_state.enacted = vec![gid(0x5a)];
    ls
}

/// `psDRepState` is `dpDRepState`, the registry as of the freeze: a DRep that changes,
/// retires or registers during the epoch does not change it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pulsers_drep_state_does_not_follow_the_live_registry() {
    let before = ask(ledger_with_a_plan(), GET_GOV_STATE).await;
    let frozen = credential_map(at(&before, &[6, 0, 2]));
    let keys: Vec<_> = frozen.iter().map(|(k, _)| k.1[0]).collect();
    assert_eq!(keys, vec![0x41, 0x42, 0x48], "the DReps as frozen");
    // `DRepState = [expiry, anchor, deposit, delegators]`. 0x41 was frozen with expiry
    // 9999; it is 330 in the live registry. The expiry is the stored one.
    let mut d = Decoder::new(&frozen[0].1);
    assert_eq!(d.array().unwrap(), Some(4));
    assert_eq!(d.u64().unwrap(), 9_999);
    assert_eq!(
        at(&frozen[0].1, &[2]),
        minicbor::to_vec(500_000_000u64).unwrap()
    );
    let mut d = Decoder::new(at(&frozen[0].1, &[3]));
    d.tag().unwrap();
    assert_eq!(d.array().unwrap(), Some(2), "both frozen delegators");

    let mut ls = ledger_with_a_plan();
    let gov = Arc::make_mut(&mut ls.gov.governance);
    let retired = gov.dreps.remove(&Hash32::from_bytes([0x41; 32])).unwrap();
    let mut registered = retired.clone();
    registered.credential =
        dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes([0x4f; 28]));
    gov.dreps
        .insert(registered.credential.to_typed_hash32(), registered);
    let updated = gov.dreps.get_mut(&Hash32::from_bytes([0x48; 32])).unwrap();
    updated.anchor = Some(Anchor {
        url: "https://example.invalid/updated".into(),
        data_hash: Hash32::from_bytes([0x4e; 32]),
    });
    updated.deposit = Lovelace(1);
    updated.delegs.clear();
    let after = ask(ls, GET_GOV_STATE).await;
    assert_eq!(
        hex::encode(at(&after, &[6, 0, 2])),
        hex::encode(at(&before, &[6, 0, 2]))
    );
}

/// `psPoolDistr` is the frozen voting stake, not the `set` snapshot that
/// `GetStakeDistribution` reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pulsers_pool_distribution_is_the_frozen_voting_stake() {
    let reply = ask(ledger_with_a_plan(), GET_GOV_STATE).await;
    let mut d = Decoder::new(at(&reply, &[6, 0, 3]));
    let n = d.map().unwrap().unwrap();
    let got: Vec<_> = (0..n)
        .map(|_| (d.bytes().unwrap()[0], d.u64().unwrap()))
        .collect();
    assert_eq!(got, vec![(0x43, 3_000_000), (0x44, 4_000_000)]);
}

/// `psPoolDistr` after a freeze in which the mark differs from the `set` snapshot, and,
/// with `deposit_counts`, a proposal's return account delegates to pool 0x11.
async fn pool_distr_after_a_freeze(deposit_counts: bool) -> Vec<(u8, u64)> {
    let mut ls = populated();
    let (p, q) = (
        Hash28::from_bytes([0x11; 28]),
        Hash28::from_bytes([0x1c; 28]),
    );
    let mark = ls.epochs.snapshots.mark.as_mut().unwrap();
    mark.pool_stake = [(p, Lovelace(5_000)), (q, Lovelace(7_000))]
        .into_iter()
        .collect();
    let set = ls.epochs.snapshots.set.as_ref().unwrap();
    assert_eq!(set.pool_stake[&p], Lovelace(1_000_000_000));
    if deposit_counts {
        let proposals = &Arc::make_mut(&mut ls.gov.governance).proposals;
        let procedure = &proposals.get(&gid(0x56)).unwrap().procedure;
        assert_eq!(procedure.deposit, Lovelace(100_000_000_000));
        let account = LedgerState::reward_account_to_hash(&procedure.return_addr);
        let mut others = proposals.clone();
        others.remove(&gid(0x5a));
        Arc::make_mut(&mut ls.gov.governance).proposals = others;
        ls.certs.reward_accounts.insert(account, Lovelace(0));
        ls.certs.delegations.insert(account, p);
    }
    ls.capture_ratification_snapshot();
    let reply = ask(ls, GET_GOV_STATE).await;
    let mut d = Decoder::new(at(&reply, &[6, 0, 3]));
    let n = d.map().unwrap().unwrap();
    (0..n)
        .map(|_| (d.bytes().unwrap()[0], d.u64().unwrap()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pulsers_pool_distribution_is_the_mark_and_not_the_set() {
    let got = pool_distr_after_a_freeze(false).await;
    assert_eq!(got, vec![(0x11, 5_000), (0x1c, 7_000)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pulsers_pool_distribution_includes_proposal_deposits() {
    let got = pool_distr_after_a_freeze(true).await;
    assert_eq!(got, vec![(0x11, 100_000_005_000), (0x1c, 7_000)]);
}

/// `rsEnactState` is the state after the plan's own enactments (`Conway/Rules/Ratify.hs`
/// L346-355), so it runs ahead of the live governance state, which keeps its own values in
/// the same reply. `ensTreasury` is `Coin 0` (L361) whatever the treasury holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_enact_state_is_the_plans_and_not_the_live_one() {
    let ls = ledger_with_a_plan();
    assert!(ls.epochs.treasury.0 > 0);
    let gov = ask(ls.clone(), GET_GOV_STATE).await;
    let ratify = ask(ls, GET_RATIFY_STATE).await;
    assert_eq!(
        hex::encode(at(&gov, &[6, 1])),
        hex::encode(&ratify),
        "GetGovState and GetRatifyState report one RatifyState"
    );
    // ensConstitution
    let constitution = at(&ratify, &[0, 1]);
    assert_eq!(
        Decoder::new(at(constitution, &[0, 0])).str().unwrap(),
        "https://enact.example/constitution"
    );
    assert_eq!(
        Decoder::new(at(constitution, &[0, 1])).bytes().unwrap(),
        [0x67; 32]
    );
    assert_eq!(
        Decoder::new(at(constitution, &[1])).bytes().unwrap(),
        [0x68; 28]
    );
    assert_ne!(at(&gov, &[2]), constitution, "cgsConstitution is live");
    // ensTreasury
    assert_eq!(at(&ratify, &[0, 4]), [0x00]);
    // ensPrevGovActionIds, against the live roots in `Proposals`.
    for (i, (planned, live)) in [(0x62, 0x50), (0x63, 0x51), (0x64, 0x52), (0x65, 0x53)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(at(&ratify, &[0, 6, i]), just_gid(planned), "root {i}");
        assert_eq!(at(&gov, &[0, 0, i]), just_gid(live), "live root {i}");
    }
}

/// `rsEnacted` holds the `GovActionState`s RATIFY ran over, with their votes as of the
/// freeze: a vote cast since is not in them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_enacted_actions_carry_the_votes_as_of_the_freeze() {
    let before = ask(ledger_with_a_plan(), GET_RATIFY_STATE).await;
    let mut d = Decoder::new(at(&before, &[1]));
    assert_eq!(d.array().unwrap(), Some(1), "one enacted action");

    let mut ls = ledger_with_a_plan();
    let gov = Arc::make_mut(&mut ls.gov.governance);
    let mut votes = gov
        .votes_by_action
        .get(&gid(0x5a))
        .cloned()
        .unwrap_or_default();
    votes.insert(
        Voter::StakePool(Hash32::from_bytes([0xEE; 32])),
        VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );
    gov.votes_by_action.insert(gid(0x5a), votes);
    let live = ask(ls.clone(), GET_GOV_STATE).await;
    let after = ask(ls, GET_RATIFY_STATE).await;
    assert_eq!(hex::encode(&after), hex::encode(&before));
    let voter = hex::encode([0xEE; 28]);
    assert!(
        hex::encode(at(&live, &[0])).contains(&voter),
        "the vote is in the live proposals"
    );
}

/// Before the first Conway boundary the state is the one the translation sets,
/// `DRComplete def (def & rsEnactStateL .~ mkEnactState govState)`
/// (`Conway/Translation.hs` L76-84): an empty snapshot, nothing enacted, expired or
/// delayed, and the live constitution and roots.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_pulser_the_state_is_the_translations() {
    let mut ls = populated();
    let gov = Arc::make_mut(&mut ls.gov.governance);
    gov.drep_pulsing_state = None;
    assert!(!gov.proposals.is_empty() && !gov.dreps.is_empty());
    assert!(!gov.last_ratified.is_empty() || !gov.last_expired.is_empty());
    let reply = ask(ls, GET_GOV_STATE).await;
    // [psProposals, psDRepDistr, psDRepState, psPoolDistr]
    assert_eq!(at(&reply, &[6, 0]), [0x84, 0x80, 0xa0, 0xa0, 0xa0]);
    assert_eq!(at(&reply, &[6, 1, 1]), [0x80], "rsEnacted");
    assert_eq!(
        at(&reply, &[6, 1, 2]),
        [0xd9, 0x01, 0x02, 0x80],
        "rsExpired"
    );
    assert_eq!(at(&reply, &[6, 1, 3]), [0xf4], "rsDelayed");
    assert_eq!(at(&reply, &[6, 1, 0, 1]), at(&reply, &[2]), "constitution");
    for i in 0..4 {
        assert_eq!(at(&reply, &[6, 1, 0, 6, i]), at(&reply, &[0, 0, i]));
    }
}

/// `cbor` with a definite length on every array and map, and the elements of every set
/// (tag 258) in ascending byte order. Everything else is copied as it is.
fn normalised(cbor: &[u8]) -> Vec<u8> {
    fn item(d: &mut Decoder, input: &[u8], in_set: bool, out: &mut Vec<u8>) {
        use minicbor::data::Type;
        let start = d.position();
        match d.datatype().unwrap() {
            Type::Tag => {
                let is_set = d.tag().unwrap() == minicbor::data::Tag::new(258);
                out.extend(&input[start..d.position()]);
                item(d, input, is_set, out);
            }
            ty @ (Type::Array | Type::ArrayIndef | Type::Map | Type::MapIndef) => {
                let is_map = matches!(ty, Type::Map | Type::MapIndef);
                let per_entry = if is_map { 2 } else { 1 };
                let len = if is_map { d.map() } else { d.array() }.unwrap();
                let mut items: Vec<Vec<u8>> = Vec::new();
                while match len {
                    Some(n) => (items.len() as u64) < n * per_entry,
                    None => d.datatype().unwrap() != Type::Break,
                } {
                    let mut one = Vec::new();
                    item(d, input, false, &mut one);
                    items.push(one);
                }
                if len.is_none() {
                    d.set_position(d.position() + 1); // the break
                }
                if in_set {
                    items.sort();
                }
                let mut header = minicbor::Encoder::new(&mut *out);
                if is_map {
                    header.map(items.len() as u64 / per_entry).unwrap();
                } else {
                    header.array(items.len() as u64).unwrap();
                }
                out.extend(items.concat());
            }
            _ => {
                d.skip().unwrap();
                out.extend(&input[start..d.position()]);
            }
        }
    }
    let (mut d, mut out) = (Decoder::new(cbor), Vec::new());
    item(&mut d, cbor, false, &mut out);
    assert_eq!(d.position(), cbor.len(), "one item");
    out
}

/// The pulser of a real cardano-node: imported from its bytes (preview, epoch 1259) and
/// served again, it comes back with the same contents.
///
/// Two things in the fixture are not as a node writes them. Every array and map has a
/// definite length, where a reply frames a map above 23 entries as indefinite
/// (`variableMapLenEncoding`, cardano-ledger 8af7a3a915, `Binary/Encoding/Encoder.hs`
/// L433-443). The elements of its sets are in no order, where a `Set` is written in
/// ascending order. So those two are normalised on both sides, and the reply's framing of
/// the large maps is asserted on its own. Map order and every other byte must agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_pulser_is_served_with_the_contents_cardano_node_wrote() {
    let data =
        include_bytes!("../../../dugite-serialization/test_fixtures/preview_govstate_e1259.cbor");
    let (gov, _) = dugite_serialization::haskell_snapshot::decode_govstate(data).unwrap();
    let wire = gov.drep_pulsing_raw.clone();
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        gov.cur_pparams.clone(),
        gov.prev_pparams.clone(),
    );
    hs.epoch = EpochNo(1259);
    hs.new_epoch_state.epoch = EpochNo(1259);
    // Not zero, so that a live treasury in `ensTreasury` would show.
    hs.new_epoch_state.treasury = 1;
    hs.new_epoch_state.gov_state = gov;
    let reply = ask(LedgerState::from_haskell_snapshot(&hs), GET_GOV_STATE).await;

    let names = ["psProposals", "psDRepDistr", "psDRepState", "psPoolDistr"];
    for (i, name) in names.into_iter().enumerate() {
        let (got, want) = (at(&reply, &[6, 0, i]), at(&wire, &[0, i]));
        assert!(want.len() > 1, "{name}: the fixture has entries");
        if i > 0 {
            assert_eq!(got[0], 0xbf, "{name}: a map above 23 entries is indefinite");
        }
        let (got, want) = (normalised(got), normalised(want));
        assert!(got == want, "{name}: {} vs {} bytes", got.len(), want.len());
    }
    let names = [
        "ensCommittee",
        "ensConstitution",
        "ensCurPParams",
        "ensPrevPParams",
        "ensTreasury",
        "ensWithdrawals",
        "ensPrevGovActionIds",
    ];
    for (i, name) in names.into_iter().enumerate() {
        assert_eq!(
            hex::encode(normalised(at(&reply, &[6, 1, 0, i]))),
            hex::encode(normalised(at(&wire, &[1, 0, i]))),
            "{name}"
        );
    }
    assert!(
        normalised(at(&reply, &[6])) == normalised(&wire),
        "the whole DRepPulsingState"
    );
}

/// `nesBprev` of an imported state is served as it was imported, before and after the
/// snapshot the node restarts from: the previous epoch's block counts are in the ledger's
/// own `nesBprev`, and a Haskell mark snapshot holds none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_previous_epochs_block_counts_are_served() {
    let pp = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
    let mut hs =
        dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(pp.clone(), pp);
    let (a, b) = (
        Hash28::from_bytes([0xA1; 28]),
        Hash28::from_bytes([0xB2; 28]),
    );
    hs.epoch = EpochNo(7);
    hs.new_epoch_state.epoch = EpochNo(7);
    hs.new_epoch_state.blocks_made_prev = [(a, 5), (b, 3)].into_iter().collect();
    hs.new_epoch_state.blocks_made_cur = [(b, 1)].into_iter().collect();
    let imported = LedgerState::from_haskell_snapshot(&hs);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot.bin");
    imported.save_snapshot(&path).unwrap();
    let restarted = LedgerState::load_snapshot(&path).unwrap();

    for ledger in [imported, restarted] {
        let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
        let blocks = |index: usize| {
            let mut d = Decoder::new(at(&reply, &[index]));
            let n = d.map().unwrap().unwrap();
            (0..n)
                .map(|_| (d.bytes().unwrap()[0], d.u64().unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(blocks(1), vec![(0xA1, 5), (0xB2, 3)], "nesBprev");
        assert_eq!(blocks(2), vec![(0xB2, 1)], "nesBcur");
    }
}
