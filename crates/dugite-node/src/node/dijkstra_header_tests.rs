//! The headers of preview's hard fork to Dijkstra (protocol version 12, slot 131760000), judged by
//! the state that cardano-node 12.0.1 had before it.
//!
//! `preview_dijkstra_fork_headers.txt` is cut from two ledger states that node stored: the one
//! after the last Conway block, slot 131759954 (tip, nonces, certificate counters, the pool
//! distribution `mark`), and the one after the first Dijkstra block (what the header must have made
//! of the nonces and counters). It has the first 30 headers of the fork, and names the pools that
//! made them; the stake of the others is one sum. The parameters are those of
//! `dugite-serialization/tests/fixtures/preview_dijkstra_fork`, from the same state.
//!
//! The same test runs over a longer chain and every pool if `DUGITE_DIJKSTRA_HEADERS` names a file
//! of that form.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use dugite_consensus::ConsensusError;
use dugite_ledger::state::header_state::{HeaderClock, HeaderHistory, HeaderState, HeaderViews};
use dugite_ledger::state::{FuturePParams, PoolRegistration, StakeSnapshot};
use dugite_ledger::LedgerState;
use dugite_primitives::block::{BlockHeader, EbReferencesAnnouncement, Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::genesis::DijkstraGenesis;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::nonce::Nonce;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::value::Lovelace;
use dugite_serialization::haskell_snapshot::pparams::decode_pparams;

use super::header_check::{prepare, Arrived, Chain, KnownProofs, Prepared, Wait};
use super::real_chain_header_tests::node_of;
use super::Node;

const FORK_EPOCH: u64 = 1525;
const CUR_1524: &[u8] = include_bytes!(
    "../../../dugite-serialization/tests/fixtures/preview_dijkstra_fork/epoch1524-cur-pparams.cbor"
);
const FUTURE_1524: &[u8] = include_bytes!(
    "../../../dugite-serialization/tests/fixtures/preview_dijkstra_fork/epoch1524-future-pparams.cbor"
);

/// Evolving, candidate, epoch, laboratory, last epoch block.
type Nonces = [Hash32; 5];

/// A chain-dependent state that cardano-node had after the header at a slot.
#[derive(Default)]
struct After {
    nonces: Nonces,
    counters: Vec<(Hash28, u64)>,
}

struct Wire {
    header: BlockHeader,
    size: u64,
}

#[derive(Default)]
struct Captured {
    tip: (u64, u64, Hash32),
    votes: u32,
    nonces: Nonces,
    pools: Vec<(Hash28, Hash32, u64)>,
    counters: Vec<(Hash28, u64)>,
    after: BTreeMap<u64, After>,
    headers: Vec<Wire>,
}

fn hash(hex: &str) -> Hash32 {
    Hash32::from_hex(hex).expect("a hash")
}

fn pool_id(hex: &str) -> Hash28 {
    Hash28::from_hex(hex).expect("a pool")
}

/// A header's own bytes, as the ChainSync client reads them.
fn read_header(bytes: &[u8]) -> BlockHeader {
    let mut wrapped = minicbor::Encoder::new(Vec::new());
    wrapped.array(2).unwrap().u8(8).unwrap();
    wrapped.tag(minicbor::data::Tag::new(24)).unwrap();
    wrapped.bytes(bytes).unwrap();
    dugite_serialization::decode::decode_wrapped_block_header(&wrapped.into_writer())
        .expect("a real header")
}

fn captured() -> Captured {
    let text = match std::env::var_os("DUGITE_DIJKSTRA_HEADERS") {
        Some(path) => std::fs::read_to_string(path).expect("DUGITE_DIJKSTRA_HEADERS"),
        None => include_str!("../../tests/fixtures/preview_dijkstra_fork_headers.txt").into(),
    };
    let mut c = Captured::default();
    let number = |s: &str| s.parse::<u64>().expect("a number");
    for line in text.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        match words[..] {
            ["tip", slot, no, h] => c.tip = (number(slot), number(no), hash(h)),
            ["votes", n] => c.votes = number(n) as u32,
            ["evolving", h] => c.nonces[0] = hash(h),
            ["candidate", h] => c.nonces[1] = hash(h),
            ["epoch", h] => c.nonces[2] = hash(h),
            ["lab", h] => c.nonces[3] = hash(h),
            ["last", h] => c.nonces[4] = hash(h),
            ["pool", id, vrf, stake] => c.pools.push((pool_id(id), hash(vrf), number(stake))),
            // Their number and keys do not matter to the pools that are named.
            ["others", stake] => {
                let id = Hash28::from_bytes([0xff; 28]);
                c.pools.push((id, Hash32::ZERO, number(stake)))
            }
            ["counter", id, n] => c.counters.push((pool_id(id), number(n))),
            ["after", slot, ref nonces @ ..] => {
                let nonces: Vec<Hash32> = nonces.iter().map(|h| hash(h)).collect();
                c.after.entry(number(slot)).or_default().nonces =
                    nonces.try_into().expect("five nonces");
            }
            ["after_counter", slot, id, n] => {
                let after = c.after.entry(number(slot)).or_default();
                after.counters.push((pool_id(id), number(n)));
            }
            ["header", h, bytes] => {
                let bytes = hex::decode(bytes).expect("hex");
                let header = read_header(&bytes);
                assert_eq!(header.header_hash, hash(h));
                let size =
                    dugite_serialization::header_size(Era::Dijkstra, &bytes).expect("a header");
                c.headers.push(Wire { header, size });
            }
            _ => panic!("{line}"),
        }
    }
    c
}

fn params(cbor: &[u8]) -> ProtocolParameters {
    decode_pparams(cbor).expect("real parameters").0
}

fn set_state(ledger: &mut LedgerState, nonces: Nonces, counters: &[(Hash28, u64)]) {
    let c = &mut ledger.consensus;
    [
        c.evolving_nonce,
        c.candidate_nonce,
        c.epoch_nonce,
        c.lab_nonce,
        c.last_epoch_block_nonce,
    ] = nonces;
    let counters: HashMap<Hash28, u64> = counters.iter().copied().collect();
    c.opcert_counters = counters;
}

fn point_at(ledger: &mut LedgerState, slot: u64, block_no: u64, hash: Hash32) {
    ledger.tip = Tip {
        point: Point::Specific(SlotNo(slot), hash),
        block_number: BlockNo(block_no),
    };
}

struct World {
    _dir: tempfile::TempDir,
    node: Node,
    /// After the last Conway block.
    ledger: LedgerState,
    captured: Captured,
}

async fn world() -> World {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut node = node_of("preview", dir.path());
    node.consensus.max_major_prot_ver = 12;
    node.consensus.set_strict_verification(true);
    let captured = captured();
    let mut ledger = node.ledger_state.read().await.clone();
    let mut mark = StakeSnapshot::empty(EpochNo(FORK_EPOCH - 1));
    let mut registered = HashMap::new();
    for &(pool_id, vrf_keyhash, stake) in &captured.pools {
        mark.pool_stake.insert(pool_id, Lovelace(stake));
        let registration = PoolRegistration {
            pool_id,
            vrf_keyhash,
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: vec![0xe0; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        registered.insert(pool_id, registration);
    }
    mark.pool_params = Arc::new(registered);
    // `mark` judges the next epoch. A `set` without a pool shows that nothing reads it.
    ledger.epochs.snapshots.set = Some(StakeSnapshot::empty(EpochNo(FORK_EPOCH - 2)));
    ledger.epochs.snapshots.mark = Some(mark);
    ledger.era = Era::Conway;
    ledger.epoch = EpochNo(FORK_EPOCH - 1);
    ledger.blocks_after_voting = Some(captured.votes);
    ledger.epochs.protocol_params = params(CUR_1524);
    Arc::make_mut(&mut ledger.gov.governance).future_pparams =
        FuturePParams::DefinitePParamsUpdate(Box::new(params(FUTURE_1524)));
    ledger.dijkstra_genesis = Some(Arc::new(DijkstraGenesis::shipped_for_tests()));
    let (slot, block_no, hash) = captured.tip;
    point_at(&mut ledger, slot, block_no, hash);
    set_state(&mut ledger, captured.nonces, &captured.counters);
    World {
        _dir: dir,
        node,
        ledger,
        captured,
    }
}

impl World {
    /// Our ledger in the epoch of the fork, for the pool distribution and parameters only.
    fn after_the_boundary(&self) -> LedgerState {
        let mut ledger = self.ledger.clone();
        let mut params = params(FUTURE_1524);
        DijkstraGenesis::shipped_for_tests().upgrade(&mut params);
        ledger.epochs.protocol_params = params;
        Arc::make_mut(&mut ledger.gov.governance).future_pparams = FuturePParams::NoPParamsUpdate;
        ledger.epochs.snapshots.set = ledger.epochs.snapshots.mark.take();
        ledger.epochs.snapshots.mark = Some(StakeSnapshot::empty(EpochNo(FORK_EPOCH)));
        ledger.epoch = EpochNo(FORK_EPOCH);
        ledger.era = Era::Dijkstra;
        ledger.blocks_after_voting = Some(0);
        ledger
    }

    /// Judge the first header after the fork by `ledger`, as the ChainSync client does before the
    /// block is fetched, and as the ledger does before the block is applied. They must agree.
    async fn judge(
        &self,
        ledger: &LedgerState,
        change: impl FnOnce(&mut BlockHeader),
    ) -> Result<(), ConsensusError> {
        let mut block = dugite_serialization::decode_block(include_bytes!(
            "../../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131760020.cbor"
        ))
        .expect("the first block of the fork");
        assert_eq!(block.header, self.captured.headers[0].header, "control");
        change(&mut block.header);
        let own = ledger.header_history();
        let mut views = HeaderViews::default();
        views.update(ledger, ledger.epoch);
        let chain = Chain {
            intersection: own.current().mark(),
            parent: own.current(),
        };
        let arrived = Arrived {
            header: &block.header,
            era: Era::Dijkstra,
            size: self.captured.headers[0].size,
        };
        let clock = HeaderClock::of(ledger);
        let (k, engine) = (ledger.security_param, &self.node.consensus);
        let of_the_peer = match prepare(&clock, &views, k, engine, &chain, &arrived) {
            Prepared::Check(check) => check.run(engine, &KnownProofs::default()),
            Prepared::Bad(e) => Err(e),
            Prepared::Wait(w) => panic!("waits: {w:?}"),
            Prepared::OlderEra => panic!("not a Praos header"),
        };
        let of_the_block = self.node.validate_stored_header(ledger, &block, false);
        // The block's check wraps a failed limit.
        let same = match (&of_the_peer, &of_the_block) {
            (Err(a), Err(b)) => {
                std::mem::discriminant(a) == std::mem::discriminant(b)
                    || b.to_string().ends_with(&a.to_string())
            }
            (a, b) => a.is_ok() == b.is_ok(),
        };
        assert!(same, "{of_the_peer:?} and {of_the_block:?}");
        of_the_peer
    }
}

/// Every header of the fork passes, judged from the last Conway block across the era boundary as
/// far as that forecast reaches, and from its own predecessor. The nonces and the counters are
/// then the ones cardano-node had.
#[tokio::test(flavor = "multi_thread")]
async fn the_real_headers_of_the_fork_pass_and_leave_the_state_cardano_node_had() {
    let w = world().await;
    let engine = &w.node.consensus;
    let clock = HeaderClock::of(&w.ledger);
    let k = w.ledger.security_param;
    let later = w.after_the_boundary();
    let (mut before_views, mut after_views) = (HeaderViews::default(), HeaderViews::default());
    before_views.update(&w.ledger, w.ledger.epoch);
    after_views.update(&later, later.epoch);

    let mut chain = HeaderHistory::new(HeaderState::of_ledger(&w.ledger));
    let last_conway = chain.current().mark();
    let (mut across, mut within, mut compared) = (0, 0, 0);
    for Wire { header, size } in &w.captured.headers {
        let slot = header.slot;
        let arrived = Arrived {
            header,
            era: Era::Dijkstra,
            size: *size,
        };
        let parent = chain.current();
        let judge = |views: &HeaderViews, intersection| {
            let chain = Chain {
                intersection,
                parent,
            };
            match prepare(&clock, views, k, engine, &chain, &arrived) {
                Prepared::Check(check) => {
                    let known = KnownProofs::default();
                    let verdict = check.run(engine, &known);
                    verdict.unwrap_or_else(|e| panic!("slot {}: {e}", slot.0));
                    true
                }
                Prepared::Bad(e) => panic!("slot {}: {e}", slot.0),
                Prepared::Wait(Wait::ForecastRange) => false,
                Prepared::Wait(w) => panic!("slot {}: {w:?}", slot.0),
                Prepared::OlderEra => panic!("not a Praos header"),
            }
        };
        let in_range = slot.0 <= w.captured.tip.0 + w.ledger.stability_window_3kf;
        assert_eq!(judge(&before_views, last_conway), in_range, "{}", slot.0);
        across += u32::from(in_range);
        // The first has its predecessor in the epoch before.
        if within + 1 < across || !in_range {
            assert!(judge(&after_views, parent.mark()));
            within += 1;
        }
        chain.follow(&clock, Era::Dijkstra, Nonce::Neutral, header);

        let Some(after) = w.captured.after.get(&slot.0) else {
            continue;
        };
        let mut theirs = later.clone();
        theirs.blocks_after_voting = None;
        point_at(
            &mut theirs,
            slot.0,
            header.block_number.0,
            header.header_hash,
        );
        set_state(&mut theirs, after.nonces, &after.counters);
        let theirs = HeaderHistory::new(HeaderState::of_ledger(&theirs));
        let tip = chain.current().tip();
        assert_eq!(chain.compare(&theirs, tip, None), Ok(1), "{}", slot.0);
        for (pool, n) in &after.counters {
            assert_eq!(chain.current().opcert_counter(pool), Some(*n), "{pool}");
        }
        compared += 1;
    }
    assert_eq!(compared, w.captured.after.len());
    assert!(compared > 0 && across >= 30);
    eprintln!(
        "{} headers: {across} judged from the last Conway block, {within} from their \
         predecessor, {compared} states compared",
        w.captured.headers.len()
    );
}

fn issuer(w: &World) -> Hash28 {
    dugite_primitives::hash::blake2b_224(&w.captured.headers[0].header.issuer_vkey)
}

/// The first real header, with one thing of the header or of the state changed: refused for that,
/// by the check before the fetch and by the one before the ledger alike.
#[tokio::test(flavor = "multi_thread")]
async fn each_rule_refuses_the_real_header_when_one_thing_is_changed() {
    use ConsensusError as E;
    let w = world().await;
    let pool = issuer(&w);
    let count = *w.ledger.consensus.opcert_counters.get(&pool).expect("one");
    w.judge(&w.ledger, |_| {}).await.expect("control");

    macro_rules! refused {
        ($what:expr, $error:pat, $change:expr) => {
            refused!($what, $error, $change, |_: &mut LedgerState| {})
        };
        ($what:expr, $error:pat, $change:expr, $state:expr) => {{
            let mut ledger = w.ledger.clone();
            ($state)(&mut ledger);
            let verdict = w.judge(&ledger, $change).await;
            assert!(matches!(verdict, Err($error)), "{}: {verdict:?}", $what);
        }};
    }
    let same = |_: &mut BlockHeader| {};
    fn mark(ledger: &mut LedgerState) -> &mut StakeSnapshot {
        ledger.epochs.snapshots.mark.as_mut().expect("mark")
    }
    fn future(ledger: &mut LedgerState) -> &mut ProtocolParameters {
        match &mut Arc::make_mut(&mut ledger.gov.governance).future_pparams {
            FuturePParams::DefinitePParamsUpdate(p) => p,
            other => panic!("{other:?}"),
        }
    }

    // `validateEnvelope`.
    refused!(
        "number",
        E::UnexpectedBlockNo { .. },
        |h: &mut BlockHeader| h.block_number = BlockNo(h.block_number.0 + 1)
    );
    refused!("era", E::WrongEra(_), same, |l: &mut LedgerState| {
        future(l).protocol_version_major = 11
    });
    refused!(
        "header size",
        E::BlockHeaderTooLarge { .. },
        same,
        |l: &mut LedgerState| future(l).max_block_header_size = 100
    );
    refused!(
        "body size",
        E::BlockBodyTooLarge { .. },
        same,
        |l: &mut LedgerState| future(l).max_block_body_size = 100
    );
    // KES and the certificate.
    refused!(
        "KES signature",
        E::InvalidKesSignature,
        |h: &mut BlockHeader| { h.kes_signature[0] ^= 1 }
    );
    refused!(
        "certificate signature",
        E::InvalidOperationalCert,
        |h: &mut BlockHeader| h.operational_cert.sigma[0] ^= 1
    );
    refused!(
        "certificate of a later period",
        E::KesPeriodBeforeCert { .. },
        |h: &mut BlockHeader| h.operational_cert.kes_period = 2_000
    );
    refused!(
        "certificate too old",
        E::KesExpired { .. },
        |h: &mut BlockHeader| h.operational_cert.kes_period = 900
    );
    refused!(
        "counter too small",
        E::OpcertSequenceRegression { .. },
        same,
        |l: &mut LedgerState| {
            l.consensus.opcert_counters.insert(pool, count + 5);
        }
    );
    // The counter is signed and is 1, so no state makes this one too far ahead. That rule is the
    // one every Praos era has (`header_check_tests`).
    // VRF.
    refused!(
        "unknown pool",
        E::UnregisteredPool { .. },
        same,
        |l: &mut LedgerState| {
            mark(l).pool_stake.remove(&pool);
        }
    );
    refused!("VRF key", E::VrfKeyMismatch, same, |l: &mut LedgerState| {
        let pools = Arc::make_mut(&mut mark(l).pool_params);
        pools.get_mut(&pool).expect("registered").vrf_keyhash = Hash32::ZERO;
    });
    refused!(
        "epoch nonce",
        E::InvalidVrfProof | E::VrfVerification(_),
        same,
        |l: &mut LedgerState| l.consensus.candidate_nonce = Hash32::ZERO
    );
    let mut poor = w.ledger.clone();
    mark(&mut poor).pool_stake.insert(pool, Lovelace(1));
    let verdict = w.judge(&poor, same).await.expect_err("leader value");
    let (reason, _) = super::header_refusal::class_of(&verdict);
    assert_eq!(reason, super::header_refusal::Reason::Leader, "{verdict}");

    // Leios. The signature is over the bytes the header came in, which stay as they are.
    let leios = |flag: bool, size: Option<u32>| {
        move |h: &mut BlockHeader| {
            let l = h.leios.as_mut().expect("a Dijkstra header");
            l.contains_leios_cert = flag;
            l.eb_announcement = size.map(|size| EbReferencesAnnouncement {
                hash: Hash32::ZERO,
                size,
            });
        }
    };
    refused!(
        "endorser block too big",
        E::LeiosEbTooBig {
            announced: 40_001,
            max: 40_000
        },
        leios(false, Some(40_001))
    );
    w.judge(&w.ledger, leios(false, Some(40_000)))
        .await
        .expect("as large as allowed");
    refused!(
        "certificate without an announcement",
        E::LeiosCertWithoutAnnouncement {
            predecessor: Some(131_759_954),
            slot: 131_760_020,
            ..
        },
        leios(true, None)
    );
    refused!(
        "no Dijkstra parameters",
        E::LeiosParametersUnknown,
        same,
        |l: &mut LedgerState| l.dijkstra_genesis = None
    );
}

/// `MaxMajorProtVer` against the version of the ledger view, not of the header.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_of_protocol_version_11_is_too_old_for_the_fork() {
    let mut w = world().await;
    w.node.consensus.max_major_prot_ver = 11;
    let verdict = w.judge(&w.ledger, |_| {}).await;
    assert!(
        matches!(
            verdict,
            Err(ConsensusError::ObsoleteNode {
                chain_pv: 12,
                node_max_pv: 11
            })
        ),
        "{verdict:?}"
    );
}
