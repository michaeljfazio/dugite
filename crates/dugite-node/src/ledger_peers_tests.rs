//! Tests of [`super`] against cardano-node 11.2.4's rules. The expected values
//! come from the Haskell source quoted on each item, not from this code.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use dugite_ledger::state::{PoolRegistration, StakeSnapshot};
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;
use dugite_primitives::value::Lovelace;
use rand::SeedableRng;

fn rng() -> rand::rngs::StdRng {
    rand::rngs::StdRng::seed_from_u64(7)
}

fn ratio(n: u64, d: u64) -> BigRational {
    BigRational::new(BigInt::from(n), BigInt::from(d))
}

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn pool(stake: u64, relay: &str) -> LedgerPool {
    LedgerPool {
        stake,
        relays: vec![RelayAccessPoint::Address(addr(relay))],
    }
}

fn equal_pools(n: usize) -> Vec<LedgerPool> {
    (0..n)
        .map(|i| pool(1_000_000_000_000, &format!("198.18.1.{}:3001", 10 + i)))
        .collect()
}

// ── The cutoff ───────────────────────────────────────────────────────────────

/// 60 equal pools: the first 54 hold exactly 90%, so `takeWhilePrev
/// (acc <= 0.9)` keeps the 55th too.
#[test]
fn sixty_equal_pools_give_fifty_five_big_ones() {
    let big = accumulate_big_ledger_stake(&equal_pools(60));
    assert_eq!(big.len(), 55);
    assert_eq!(big[53].accumulated, ratio(9, 10));
    assert_eq!(big[54].accumulated, ratio(55, 60));
    assert!(big.iter().all(|p| p.relative == ratio(1, 60)));
}

/// 10 pools of 4, 20 of 2, 30 of 1 (total 110, 90% = 99): the large ones
/// reach 80, and the 20th one-stake pool is preceded by exactly 99.
#[test]
fn the_pool_after_exactly_ninety_percent_is_big() {
    let mut pools = Vec::new();
    for (count, stake) in [(10, 4u64), (20, 2), (30, 1)] {
        for _ in 0..count {
            pools.push(pool(stake, "198.18.1.1:3001"));
        }
    }
    assert_eq!(accumulate_big_ledger_stake(&pools).len(), 50);
}

/// When 90% is not hit exactly, the pool that crosses it is big and the next
/// is not.
#[test]
fn the_pool_that_crosses_ninety_percent_is_big_and_the_next_is_not() {
    let pools = vec![
        pool(50, "198.18.1.1:3001"),
        pool(39, "198.18.1.2:3001"),
        pool(2, "198.18.1.3:3001"), // before it: 89 of 100
        pool(1, "198.18.1.4:3001"), // before it: 91
        pool(8, "198.18.1.5:3001"),
    ];
    let big = accumulate_big_ledger_stake(&pools);
    assert_eq!(big.len(), 3);
    assert_eq!(big[2].accumulated, ratio(91, 100));
}

#[test]
fn no_stake_means_no_big_pools() {
    assert!(accumulate_big_ledger_stake(&[]).is_empty());
    assert!(accumulate_big_ledger_stake(&[pool(0, "198.18.1.1:3001")]).is_empty());
}

/// Stakes beyond f64 precision (totals around 1e18): exactly 90% before a
/// pool keeps it, one lovelace more does not. A float threshold cannot tell
/// these two cases apart.
#[test]
fn the_cutoff_is_exact_beyond_float_precision() {
    const M: u64 = 111_111_111_111_111_111; // total 10M
    let exact = [
        pool(9 * M, "198.18.1.1:3001"),
        pool(M - 1, "198.18.1.2:3001"),
        pool(1, "198.18.1.3:3001"),
    ];
    assert_eq!(
        accumulate_big_ledger_stake(&exact).len(),
        2,
        "9M before the second: kept"
    );
    let over = [
        pool(9 * M + 1, "198.18.1.1:3001"),
        pool(M - 2, "198.18.1.2:3001"),
        pool(1, "198.18.1.3:3001"),
    ];
    assert_eq!(
        accumulate_big_ledger_stake(&over).len(),
        1,
        "9M + 1 before the second: not kept"
    );
}

/// The boundary pool with the real shipped mainnet snapshot: its pools'
/// relative stakes (at 1e-15 resolution) as ledger stakes, scaled by 9, and
/// the rest of the stake placed after the last pool so the pools before the
/// last hold EXACTLY 90%. cardano-node keeps the last pool (the 54-vs-55
/// boundary at mainnet's scale and shape); a strict `<` drops it.
#[test]
fn the_real_mainnet_snapshot_keeps_its_boundary_pool() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/mainnet/peer-snapshot.json"
    ))
    .expect("config/mainnet/peer-snapshot.json");
    let snapshot = parse_peer_snapshot(&text).expect("the shipped snapshot parses");
    let n = snapshot.pools.len();
    assert!(n > 100, "a real mainnet snapshot");
    let unit = BigRational::from_integer(BigInt::from(10u64.pow(15)));
    let stakes: Vec<u64> = snapshot
        .pools
        .iter()
        .map(|p| {
            let s = (&p.relative * &unit).floor().to_integer();
            9 * u64::try_from(s).expect("a relative stake is at most 1")
        })
        .collect();
    let before_last: u64 = stakes[..n - 1].iter().sum(); // 9P
    let last = stakes[n - 1];
    let mut rest = before_last / 9 - last; // total 10P = 9P + last + rest
    let mut pools: Vec<LedgerPool> = stakes
        .iter()
        .enumerate()
        .map(|(i, s)| pool(*s, &format!("198.18.{}.{}:3001", 2 + i / 250, i % 250)))
        .collect();
    let piece = (last / 2).max(1);
    while rest > 0 {
        let s = piece.min(rest);
        pools.push(pool(s, "198.18.9.1:3001"));
        rest -= s;
    }
    pools.sort_by_key(|p| std::cmp::Reverse(p.stake));
    let total: u128 = pools.iter().map(|p| u128::from(p.stake)).sum();
    let prefix: u128 = pools[..n - 1].iter().map(|p| u128::from(p.stake)).sum();
    assert_eq!(
        prefix * 10,
        total * 9,
        "setup: exactly 90% before the boundary pool"
    );
    let big = accumulate_big_ledger_stake(&pools);
    assert_eq!(
        big.len(),
        n,
        "the boundary pool is big, the next one is not"
    );
}

// ── Relays ───────────────────────────────────────────────────────────────────

#[test]
fn relay_forms_map_as_consensus_get_peers_does() {
    let v4 = [198, 18, 0, 1];
    // IPv6 2001:db8::1 in cardano-ledger's wire order (four LE words).
    let v6_addr: std::net::Ipv6Addr = "2001:db8::1".parse().unwrap();
    let mut v6 = [0u8; 16];
    for (i, w) in v6_addr.octets().chunks(4).enumerate() {
        for j in 0..4 {
            v6[i * 4 + j] = w[3 - j];
        }
    }
    let cases: Vec<(Relay, Option<RelayAccessPoint>)> = vec![
        (
            Relay::SingleHostAddr {
                port: Some(3001),
                ipv4: Some(v4),
                ipv6: None,
            },
            Some(RelayAccessPoint::Address(addr("198.18.0.1:3001"))),
        ),
        (
            Relay::SingleHostAddr {
                port: Some(3001),
                ipv4: None,
                ipv6: Some(v6),
            },
            Some(RelayAccessPoint::Address(addr("[2001:db8::1]:3001"))),
        ),
        // Dual stack: the IPv4 address only.
        (
            Relay::SingleHostAddr {
                port: Some(3001),
                ipv4: Some(v4),
                ipv6: Some(v6),
            },
            Some(RelayAccessPoint::Address(addr("198.18.0.1:3001"))),
        ),
        // No port, or no address: unusable.
        (
            Relay::SingleHostAddr {
                port: None,
                ipv4: Some(v4),
                ipv6: None,
            },
            None,
        ),
        (
            Relay::SingleHostAddr {
                port: Some(3001),
                ipv4: None,
                ipv6: None,
            },
            None,
        ),
        (
            Relay::SingleHostName {
                port: Some(6000),
                dns_name: "r.example".into(),
            },
            Some(RelayAccessPoint::Domain {
                name: "r.example".into(),
                port: 6000,
            }),
        ),
        (
            Relay::SingleHostName {
                port: None,
                dns_name: "r.example".into(),
            },
            Some(RelayAccessPoint::SrvDomain {
                name: "r.example".into(),
            }),
        ),
        (
            Relay::MultiHostName {
                dns_name: "m.example".into(),
            },
            Some(RelayAccessPoint::SrvDomain {
                name: "m.example".into(),
            }),
        ),
    ];
    for (relay, expected) in cases {
        assert_eq!(relay_access_point(&relay), expected, "{relay:?}");
    }
}

fn registration(id: u8, relays: Vec<Relay>) -> PoolRegistration {
    PoolRegistration {
        pool_id: Hash28::from_bytes([id; 28]),
        vrf_keyhash: Hash32::from_bytes([id; 32]),
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: vec![0xe0; 29],
        owners: vec![],
        relays,
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    }
}

fn host(name: &str) -> Relay {
    Relay::SingleHostName {
        port: Some(3001),
        dns_name: name.into(),
    }
}

/// `queryStakePoolRelays` over the SET snapshot's pools, current relays then
/// future ones; pools without a usable relay dropped; stake descending with
/// ties in pool-id order.
#[test]
fn ledger_pools_follow_query_stake_pool_relays() {
    let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let mut set = StakeSnapshot::empty(EpochNo(1));
    let params = Arc::make_mut(&mut ls.certs.pool_params);
    // 0x03 and 0x01 tie at 5; 0x02 has 9; 0x04 has no usable relay; 0x05 is
    // registered but not in the set snapshot.
    params.insert(
        Hash28::from_bytes([3; 28]),
        registration(3, vec![host("c")]),
    );
    params.insert(
        Hash28::from_bytes([1; 28]),
        registration(1, vec![host("a")]),
    );
    params.insert(
        Hash28::from_bytes([2; 28]),
        registration(2, vec![host("b")]),
    );
    params.insert(
        Hash28::from_bytes([4; 28]),
        registration(
            4,
            vec![Relay::SingleHostAddr {
                port: None,
                ipv4: Some([1, 2, 3, 4]),
                ipv6: None,
            }],
        ),
    );
    params.insert(
        Hash28::from_bytes([5; 28]),
        registration(5, vec![host("e")]),
    );
    ls.certs.future_pool_params.insert(
        Hash28::from_bytes([1; 28]),
        registration(1, vec![host("a2")]),
    );
    for (id, stake) in [(3u8, 5u64), (1, 5), (2, 9), (4, 7)] {
        set.pool_stake
            .insert(Hash28::from_bytes([id; 28]), Lovelace(stake));
    }
    // The first epoch with stake: a MARK and no SET. cardano-node's `nesPd` is empty.
    ls.epochs.snapshots.mark = Some(set.clone());
    assert_eq!(ledger_pools(&ls), vec![]);
    ls.epochs.snapshots.set = Some(set);
    let pools = ledger_pools(&ls);
    let dom = |n: &str| RelayAccessPoint::Domain {
        name: n.into(),
        port: 3001,
    };
    assert_eq!(
        pools,
        vec![
            LedgerPool {
                stake: 9,
                relays: vec![dom("b")]
            },
            LedgerPool {
                stake: 5,
                relays: vec![dom("a"), dom("a2")]
            },
            LedgerPool {
                stake: 5,
                relays: vec![dom("c")]
            },
        ]
    );
}

// ── The snapshot file ────────────────────────────────────────────────────────

fn snapshot_json(point: &str, magic: u32, pools: &str) -> String {
    format!(
        r#"{{ "NodeToClientVersion": 23, "NetworkMagic": {magic}, "Point": {point}, "bigLedgerPools": [ {pools} ] }}"#
    )
}

const POINT: &str = r#"{ "blockPointHash": "7021b0be", "blockPointSlot": 200803835 }"#;

#[test]
fn snapshot_stakes_are_exact_and_relays_take_every_form() {
    let text = snapshot_json(
        POINT,
        764824073,
        r#"{ "accumulatedStake": 0.9004963876689663, "relativeStake": 1e-3, "relays": [
             { "address": "170.23.181.50", "port": 6001 },
             { "address": "2001:db8::1", "port": 6002 },
             { "address": "relay.example", "port": 3001 },
             { "address": "srv.example." },
             { "address": "bad-port.example", "port": "3001" } ] }"#,
    );
    let s = parse_peer_snapshot(&text).unwrap();
    assert_eq!(s.network_magic, 764824073);
    assert_eq!(s.slot(), Some(200803835));
    let p = &s.pools[0];
    assert_eq!(
        p.accumulated,
        BigRational::new(
            BigInt::from(9004963876689663u64),
            BigInt::from(10u64.pow(16))
        )
    );
    assert_eq!(p.relative, ratio(1, 1000));
    assert_eq!(
        p.relays,
        vec![
            RelayAccessPoint::Address(addr("170.23.181.50:6001")),
            RelayAccessPoint::Address(addr("[2001:db8::1]:6002")),
            RelayAccessPoint::Domain {
                name: "relay.example.".into(),
                port: 3001
            },
            RelayAccessPoint::SrvDomain {
                name: "srv.example.".into()
            },
            RelayAccessPoint::SrvDomain {
                name: "bad-port.example.".into()
            },
        ]
    );
}

#[test]
fn snapshot_parse_refuses_what_cardano_node_refuses() {
    let pool = r#"{ "accumulatedStake": 0.5, "relativeStake": 0.5, "relays": [ { "address": "1.2.3.4", "port": 1 } ] }"#;
    let bad = [
        snapshot_json(POINT, 1, pool)
            .replace("\"NodeToClientVersion\": 23", "\"NodeToClientVersion\": 22"),
        snapshot_json(POINT, 1, pool).replace("\"NetworkMagic\": 1,", ""),
        snapshot_json(
            POINT,
            1,
            &pool.replace(r#"[ { "address": "1.2.3.4", "port": 1 } ]"#, "[]"),
        ),
        snapshot_json(POINT, 1, &pool.replace("0.5,", "\"0.5\",")),
        r#"[ { "addr": "1.2.3.4", "port": 3001 } ]"#.to_string(),
        "not json".to_string(),
    ];
    for text in bad {
        assert!(parse_peer_snapshot(&text).is_err(), "{text}");
    }
    let origin = parse_peer_snapshot(&snapshot_json(r#""origin""#, 1, pool)).unwrap();
    assert_eq!(origin.point, SnapshotPoint::Genesis);
}

/// The comparison of the snapshot with the chain: once per snapshot point and per
/// change of the judgement to TooOld, and not before the immutable tip is there.
#[test]
fn a_peer_snapshot_is_compared_with_the_chain_when_cardano_node_does() {
    let point = |slot: u64| SnapshotPoint::Block {
        slot,
        hash: vec![slot as u8; 32],
    };
    let slots = |due: Vec<(u64, Vec<u8>)>| due.into_iter().map(|(s, _)| s).collect::<Vec<_>>();
    let (a, b) = (point(100), point(200));
    let mut c = PeerSnapshotCheck::default();

    c.observe(None, true);
    assert!(c.take_due(1000).is_empty(), "no snapshot");
    // The first snapshot, on a node that is behind already.
    c.observe(Some(&a), true);
    c.observe(Some(&a), true);
    assert!(c.take_due(99).is_empty(), "its slot is not immutable yet");
    assert_eq!(slots(c.take_due(100)), vec![100], "once");
    // A reload with the same point changes nothing, one with another does.
    c.observe(Some(&a), true);
    assert!(c.take_due(1000).is_empty());
    c.observe(Some(&b), true);
    assert_eq!(slots(c.take_due(1000)), vec![200]);
    // Without a snapshot the last one stays the governor's.
    c.observe(None, true);
    c.observe(None, false);
    assert!(c.take_due(1000).is_empty());
    c.observe(None, true);
    assert_eq!(slots(c.take_due(1000)), vec![200], "behind again");
    // On a node that has caught up nothing is compared until it falls behind.
    let mut c = PeerSnapshotCheck::default();
    c.observe(Some(&a), false);
    assert!(c.take_due(1000).is_empty());
    c.observe(Some(&a), true);
    assert_eq!(slots(c.take_due(1000)), vec![100]);
    // The genesis point has no block to compare.
    let mut c = PeerSnapshotCheck::default();
    c.observe(Some(&SnapshotPoint::Genesis), true);
    assert!(c.take_due(1000).is_empty());
}

fn check(
    text: Result<String, String>,
    ulp: UseLedgerPeers,
    genesis: bool,
) -> Result<PeerSnapshotDecision, PeerSnapshotError> {
    check_peer_snapshot("peer-snapshot.json", text, ulp, 764824073, genesis)
}

/// cardano-node `Run.hs` `updateLedgerPeerSnapshot`, branch by branch.
#[test]
fn startup_snapshot_checks_match_update_ledger_peer_snapshot() {
    let pool = r#"{ "accumulatedStake": 0.5, "relativeStake": 0.5, "relays": [ { "address": "1.2.3.4", "port": 1 } ] }"#;
    let good = || Ok(snapshot_json(POINT, 764824073, pool));
    let after = |s| UseLedgerPeers::After(s);
    // Ledger peers off: no snapshot, whatever the file.
    assert!(matches!(
        check(Err("missing".into()), UseLedgerPeers::Dont, true),
        Ok(PeerSnapshotDecision::None)
    ));
    // Unreadable: fatal in Genesis mode, dropped in Praos mode.
    assert!(matches!(
        check(Err("missing".into()), after(1), true),
        Err(PeerSnapshotError::Unreadable { .. })
    ));
    assert!(matches!(
        check(Ok("{}".into()), after(1), false),
        Ok(PeerSnapshotDecision::DroppedUnreadable(_))
    ));
    // Genesis point and wrong magic: fatal in both modes.
    for genesis in [true, false] {
        assert!(matches!(
            check(
                Ok(snapshot_json(r#""origin""#, 764824073, pool)),
                after(1),
                genesis
            ),
            Err(PeerSnapshotError::GenesisPoint { .. })
        ));
        assert!(matches!(
            check(Ok(snapshot_json(POINT, 2, pool)), after(1), genesis),
            Err(PeerSnapshotError::WrongMagic {
                ours: 764824073,
                file: 2,
                ..
            })
        ));
        // Older than useLedgerAfterSlot: fatal in both modes; at it, accepted.
        assert!(matches!(
            check(good(), after(200803836), genesis),
            Err(PeerSnapshotError::TooOld { .. })
        ));
        assert!(matches!(
            check(good(), after(200803835), genesis),
            Ok(PeerSnapshotDecision::Use(_))
        ));
        assert!(matches!(
            check(good(), UseLedgerPeers::Always, genesis),
            Ok(PeerSnapshotDecision::Use(_))
        ));
    }
}

#[test]
fn use_ledger_after_slot_zero_is_always() {
    assert_eq!(UseLedgerPeers::from_topology(None), UseLedgerPeers::Dont);
    assert_eq!(
        UseLedgerPeers::from_topology(Some(-1)),
        UseLedgerPeers::Dont
    );
    assert_eq!(
        UseLedgerPeers::from_topology(Some(0)),
        UseLedgerPeers::Always
    );
    assert_eq!(
        UseLedgerPeers::from_topology(Some(7)),
        UseLedgerPeers::After(7)
    );
    assert!(UseLedgerPeers::Always.ledger_peers_available(None));
    assert!(!UseLedgerPeers::After(7).ledger_peers_available(None));
    assert!(!UseLedgerPeers::After(7).ledger_peers_available(Some(6)));
    assert!(UseLedgerPeers::After(7).ledger_peers_available(Some(7)));
}

// ── Source choice ────────────────────────────────────────────────────────────

fn snapshot_at(slot: u64) -> PeerSnapshot {
    PeerSnapshot {
        point: SnapshotPoint::Block {
            slot,
            hash: vec![0; 32],
        },
        network_magic: 764824073,
        pools: vec![BigPool {
            accumulated: ratio(1, 2),
            relative: ratio(1, 2),
            relays: vec![RelayAccessPoint::Address(addr("198.18.0.10:3001"))],
        }],
    }
}

/// `stakeMapWithSlotOverSource` with 11.2.4's mainnet values
/// (A = 200620811, S = 200803835), the slot being the IMMUTABLE tip's.
#[test]
fn source_choice_follows_stake_map_with_slot_over_source() {
    const A: u64 = 200_620_811;
    const S: u64 = 200_803_835;
    let ulp = UseLedgerPeers::After(A);
    let snap = snapshot_at(S);
    let source = |imm: Option<u64>, snap: Option<&PeerSnapshot>, ulp| {
        stake_map_over_source(&SourceMaps::default(), imm, ulp, snap, || equal_pools(60)).1
    };
    assert_eq!(source(Some(A + 1000), Some(&snap), ulp), Source::Snapshot);
    assert_eq!(
        source(Some(S), Some(&snap), ulp),
        Source::Snapshot,
        "equality: snapshot"
    );
    assert_eq!(source(Some(S + 1), Some(&snap), ulp), Source::Ledger);
    assert_eq!(
        source(None, Some(&snap), ulp),
        Source::Snapshot,
        "Origin counts as 0"
    );
    assert_eq!(source(Some(A - 1), None, ulp), Source::None);
    assert_eq!(source(Some(A), None, ulp), Source::Ledger);
    // A snapshot older than useLedgerAfterSlot is never the source.
    assert_eq!(
        source(Some(10), Some(&snapshot_at(A - 1)), ulp),
        Source::None
    );
    assert_eq!(source(None, None, UseLedgerPeers::Always), Source::Ledger);
    // The ledger map is the cutoff: 55 of 60 equal pools.
    let (maps, _) = stake_map_over_source(
        &SourceMaps::default(),
        Some(S + 1),
        ulp,
        Some(&snap),
        || equal_pools(60),
    );
    assert_eq!(maps.big.len(), 55);
    assert_eq!(maps.cached_slot, None);
}

#[test]
fn an_unchanged_snapshot_slot_reuses_the_cached_maps() {
    let snap = snapshot_at(100);
    let (first, _) = stake_map_over_source(
        &SourceMaps::default(),
        Some(1),
        UseLedgerPeers::Always,
        Some(&snap),
        Vec::new,
    );
    assert_eq!(first.cached_slot, Some(100));
    let mut marked = first.clone();
    marked.big.insert(ratio(9, 10), vec![]);
    let (again, _) = stake_map_over_source(
        &marked,
        Some(2),
        UseLedgerPeers::Always,
        Some(&snap),
        Vec::new,
    );
    assert_eq!(again, marked, "same slot: the cached maps, not a rebuild");
}

// ── Picks ────────────────────────────────────────────────────────────────────

#[test]
fn picks_are_stake_weighted_with_replacement() {
    // Two pools: 0.1 and 0.9 of the stake; x is uniform on [0, 0.9], so the
    // second is picked with probability 8/9.
    let mut big = BigPeerMap::new();
    big.insert(
        ratio(1, 10),
        vec![RelayAccessPoint::Address(addr("198.18.0.1:1"))],
    );
    big.insert(
        ratio(1, 1),
        vec![RelayAccessPoint::Address(addr("198.18.0.2:1"))],
    );
    let maps = SourceMaps {
        all: big.clone(),
        big,
        cached_slot: None,
    };
    let picks = pick_ledger_peers(&mut rng(), &maps, LedgerPeersKind::Big, 9000);
    assert_eq!(picks.len(), 9000, "n draws, with replacement");
    let second = picks
        .iter()
        .filter(|p| **p == RelayAccessPoint::Address(addr("198.18.0.2:1")))
        .count();
    assert!((7700..8300).contains(&second), "about 8000: {second}");
    // An empty all-peers map gives nothing.
    let none = SourceMaps {
        all: BigPeerMap::new(),
        ..maps
    };
    assert!(pick_ledger_peers(&mut rng(), &none, LedgerPeersKind::Big, 5).is_empty());
}

/// Ordinary ledger peers are picked from every pool, by the square root of its stake
/// (`accPoolStake`, `recomputeRelativeStake SingAllLedgerPeers`).
#[test]
fn ordinary_picks_are_weighted_by_the_square_root_of_the_stake() {
    let relay = |i: u8| RelayAccessPoint::Address(addr(&format!("198.18.0.{i}:1")));
    let pool = |stake, i| LedgerPool {
        stake,
        relays: vec![relay(i)],
    };
    // The first holds 99%, so it is the only big pool.
    let pools = vec![pool(9900, 1), pool(100, 2), pool(0, 3)];
    let (maps, _) = stake_map_over_source(
        &SourceMaps::default(),
        Some(1),
        UseLedgerPeers::Always,
        None,
        || pools,
    );
    assert_eq!(maps.big.len(), 1);
    assert_eq!(maps.all.len(), 2, "the pool with no stake adds no key");
    assert_eq!(maps.all.keys().last(), Some(&ratio(1, 1)));
    let count = |kind, i| {
        let picks = pick_ledger_peers(&mut rng(), &maps, kind, 10_000);
        assert_eq!(picks.len(), 10_000);
        picks.iter().filter(|p| **p == relay(i)).count()
    };
    // 10 / (99.5 + 10) of the draws; by the stake it would be one in a hundred.
    let second = count(LedgerPeersKind::All, 2);
    assert!((800..1030).contains(&second), "about 913: {second}");
    assert_eq!(count(LedgerPeersKind::All, 3), 0);
    assert_eq!(count(LedgerPeersKind::Big, 2), 0);
}

#[test]
fn a_snapshot_serves_ordinary_requests_too() {
    let snap = snapshot_at(100);
    let (maps, source) = stake_map_over_source(
        &SourceMaps::default(),
        Some(1),
        UseLedgerPeers::Always,
        Some(&snap),
        Vec::new,
    );
    assert_eq!(source, Source::Snapshot);
    let picks = pick_ledger_peers(&mut rng(), &maps, LedgerPeersKind::All, 3);
    assert_eq!(picks, vec![snap.pools[0].relays[0].clone(); 3]);
}

#[test]
fn a_draw_past_the_last_key_picks_nothing() {
    let mut big = BigPeerMap::new();
    big.insert(
        ratio(1, 100_000),
        vec![RelayAccessPoint::Address(addr("198.18.0.1:1"))],
    );
    let maps = SourceMaps {
        all: big.clone(),
        big,
        cached_slot: None,
    };
    let picks = pick_ledger_peers(&mut rng(), &maps, LedgerPeersKind::Big, 1000);
    assert!(
        picks.len() < 10,
        "almost every draw is past 1/100000: {}",
        picks.len()
    );
}

// ── DNS ──────────────────────────────────────────────────────────────────────

/// A scripted resolver: SRV answers, A/AAAA answers, a delay, and counters.
#[derive(Default)]
struct Script {
    srv: Vec<SrvRecord>,
    ips: Vec<IpAddr>,
    delay: Option<Duration>,
    srv_calls: AtomicUsize,
    a_calls: AtomicUsize,
    aaaa_calls: AtomicUsize,
    /// The AAAA queries never answer.
    aaaa_hangs: bool,
    a_targets: std::sync::Mutex<Vec<String>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl Script {
    async fn enter(&self) {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        if let Some(d) = self.delay {
            tokio::time::sleep(d).await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl DnsResolver for Script {
    async fn srv_lookup(&self, _host: &str) -> Result<Vec<SrvRecord>, String> {
        self.srv_calls.fetch_add(1, Ordering::SeqCst);
        self.enter().await;
        Ok(self.srv.clone())
    }
    async fn a_aaaa_lookup(&self, _host: &str) -> Vec<IpAddr> {
        self.ips.clone()
    }
    async fn a_lookup(&self, host: &str) -> Vec<IpAddr> {
        self.a_calls.fetch_add(1, Ordering::SeqCst);
        self.a_targets.lock().unwrap().push(host.to_string());
        self.enter().await;
        self.ips.iter().copied().filter(IpAddr::is_ipv4).collect()
    }
    async fn aaaa_lookup(&self, _host: &str) -> Vec<IpAddr> {
        self.aaaa_calls.fetch_add(1, Ordering::SeqCst);
        if self.aaaa_hangs {
            std::future::pending::<()>().await;
        }
        self.enter().await;
        self.ips.iter().copied().filter(IpAddr::is_ipv6).collect()
    }
}

fn srv(priority: u16, weight: u16, port: u16, target: &str) -> SrvRecord {
    SrvRecord {
        priority,
        weight,
        port,
        target: target.into(),
        ips: vec![],
    }
}

/// One SRV query, root targets dropped, only the lowest priority, ONE target
/// followed by ONE A/AAAA lookup with the SRV port: no recursion.
#[tokio::test]
async fn srv_follows_one_target_of_the_lowest_priority() {
    let script = Arc::new(Script {
        srv: vec![
            srv(0, 5, 1, "."),
            srv(20, 5, 2, "low.example"),
            srv(10, 5, 3001, "top.example"),
        ],
        ips: vec!["198.18.5.1".parse().unwrap()],
        ..Default::default()
    });
    let out = resolve_ledger_peers(
        script.clone(),
        vec![RelayAccessPoint::SrvDomain {
            name: "pool.example".into(),
        }],
        DnsLimits::default(),
        &mut rng(),
    )
    .await;
    let addrs: Vec<_> = out.into_values().flatten().collect();
    assert_eq!(addrs, vec![addr("198.18.5.1:3001")]);
    assert_eq!(script.srv_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *script.a_targets.lock().unwrap(),
        vec!["top.example".to_string()]
    );
}

/// The weighted draw: `pick = randomR (0, sum)` (inclusive), then the
/// first record whose running weight sum is `>= pick`.
#[test]
fn srv_weighted_draw_matches_the_cdf() {
    // Records (w=1, w=3): cdf keys 1 -> A, 4 -> B; pick uniform on 0..=4:
    // 0,1 -> A; 2,3,4 -> B. So B is drawn 3/5 of the time.
    let mut r = rng();
    let mut b = 0;
    for _ in 0..5000 {
        let t = choose_srv_target(&mut r, vec![srv(1, 1, 1, "a"), srv(1, 3, 1, "b")]).unwrap();
        if t.target == "b" {
            b += 1;
        }
    }
    assert!((2850..3150).contains(&b), "about 3000: {b}");
    // All weights zero: the first record.
    let t = choose_srv_target(&mut r, vec![srv(1, 0, 1, "a"), srv(1, 0, 1, "b")]).unwrap();
    assert_eq!(t.target, "a");
}

/// A hostile pool record: an SRV answer with 100,000 records. The lookup
/// looks at no more than `max_srv_records` of them, follows one, and ends.
#[tokio::test]
async fn a_huge_srv_answer_is_bounded() {
    let records: Vec<SrvRecord> = (0..100_000)
        .map(|i| srv(0, 1, 3001, &format!("t{i}.example")))
        .collect();
    let script = Arc::new(Script {
        srv: records,
        ips: vec!["198.18.5.2".parse().unwrap()],
        ..Default::default()
    });
    let limits = DnsLimits {
        max_srv_records: 16,
        ..DnsLimits::default()
    };
    let out = resolve_ledger_peers(
        script.clone(),
        vec![RelayAccessPoint::SrvDomain {
            name: "evil.example".into(),
        }],
        limits,
        &mut rng(),
    )
    .await;
    assert_eq!(out.into_values().flatten().count(), 1);
    assert_eq!(
        script.a_calls.load(Ordering::SeqCst),
        1,
        "one target followed"
    );
    let target = script.a_targets.lock().unwrap()[0].clone();
    let n: usize = target
        .trim_start_matches('t')
        .trim_end_matches(".example")
        .parse()
        .unwrap();
    assert!(
        n < 16,
        "the target comes from the first 16 records: {target}"
    );
}

/// A resolver that never answers: every query gives up at the 3 s timeout.
#[tokio::test(start_paused = true)]
async fn a_slow_resolver_is_cut_off_at_the_query_timeout() {
    let script = Arc::new(Script {
        srv: vec![srv(0, 1, 3001, "t.example")],
        ips: vec!["198.18.5.3".parse().unwrap()],
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    });
    let start = tokio::time::Instant::now();
    let out = resolve_ledger_peers(
        script,
        vec![
            RelayAccessPoint::SrvDomain {
                name: "slow.example".into(),
            },
            RelayAccessPoint::Domain {
                name: "slow2.example".into(),
                port: 1,
            },
        ],
        DnsLimits::default(),
        &mut rng(),
    )
    .await;
    assert!(out.values().all(|s| s.is_empty()));
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(3),
        "the 3 s query timeout"
    );
}

/// At most 8 lookups at once (`maxDNSConcurrency`).
#[tokio::test(start_paused = true)]
async fn at_most_eight_lookups_run_at_once() {
    let script = Arc::new(Script {
        ips: vec!["198.18.5.4".parse().unwrap()],
        delay: Some(Duration::from_millis(100)),
        ..Default::default()
    });
    let domains: Vec<_> = (0..40)
        .map(|i| RelayAccessPoint::Domain {
            name: format!("d{i}.example"),
            port: 1,
        })
        .collect();
    // One query per lookup, so the queries in flight count the lookups.
    let limits = DnsLimits {
        lookup_type: DnsLookupType::AOnly,
        ..DnsLimits::default()
    };
    let out = resolve_ledger_peers(script.clone(), domains, limits, &mut rng()).await;
    assert_eq!(out.len(), 40);
    assert_eq!(script.max_in_flight.load(Ordering::SeqCst), 8);
}

// ── The worker ───────────────────────────────────────────────────────────────

struct Imm {
    slot: Option<u64>,
    pools: Vec<LedgerPool>,
    reads: AtomicUsize,
}

impl ImmutableLedger for Imm {
    fn immutable_tip_slot(&self) -> Option<u64> {
        self.slot
    }
    fn immutable_ledger_pools(&self) -> Vec<LedgerPool> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.pools.clone()
    }
}

fn worker(
    ulp: UseLedgerPeers,
    snapshot: Option<PeerSnapshot>,
    resolver: Arc<dyn DnsResolver>,
) -> LedgerPeersWorker {
    LedgerPeersWorker::new(ulp, snapshot, resolver, DnsLimits::default(), rng())
}

/// The first request builds the maps at once; they then live 1847 s (30 s
/// while empty); the answer carries a 5 s TTL.
#[tokio::test]
async fn the_worker_keeps_its_maps_for_their_lifetime() {
    let resolver: Arc<dyn DnsResolver> = Arc::new(Script::default());
    let ledger = Imm {
        slot: Some(500),
        pools: equal_pools(60),
        reads: AtomicUsize::new(0),
    };
    let mut w = worker(UseLedgerPeers::After(100), None, resolver.clone());
    let t0 = Instant::now();
    let (addrs, ttl) = w
        .request(t0, LedgerPeersKind::Big, 15, &ledger)
        .await
        .expect("ledger source");
    assert_eq!(ttl, Duration::from_secs(5));
    assert!(!addrs.is_empty() && addrs.len() <= 15);
    assert_eq!(ledger.reads.load(Ordering::SeqCst), 1);
    w.request(
        t0 + Duration::from_secs(1847),
        LedgerPeersKind::Big,
        15,
        &ledger,
    )
    .await;
    assert_eq!(
        ledger.reads.load(Ordering::SeqCst),
        1,
        "still within 1847 s"
    );
    w.request(
        t0 + Duration::from_secs(1848),
        LedgerPeersKind::Big,
        15,
        &ledger,
    )
    .await;
    assert_eq!(
        ledger.reads.load(Ordering::SeqCst),
        2,
        "rebuilt after 1847 s"
    );

    // Before useLedgerAfterSlot and no snapshot: nothing, retried after 30 s.
    let early = Imm {
        slot: Some(50),
        pools: equal_pools(60),
        reads: AtomicUsize::new(0),
    };
    let mut w = worker(UseLedgerPeers::After(100), None, resolver);
    assert!(w
        .request(t0, LedgerPeersKind::Big, 15, &early)
        .await
        .is_none());
    assert_eq!(w.source(), Source::None);
    let later = Imm {
        slot: Some(100),
        ..early
    };
    assert!(
        w.request(
            t0 + Duration::from_secs(30),
            LedgerPeersKind::Big,
            15,
            &later
        )
        .await
        .is_none(),
        "30 s: not yet"
    );
    assert!(
        w.request(
            t0 + Duration::from_secs(31),
            LedgerPeersKind::Big,
            15,
            &later
        )
        .await
        .is_some(),
        "after 30 s"
    );
}

/// Of each domain's addresses one is kept, at random.
#[tokio::test]
async fn one_address_is_kept_per_domain() {
    let resolver: Arc<dyn DnsResolver> = Arc::new(Script {
        ips: (1..=4)
            .map(|i| format!("198.18.6.{i}").parse().unwrap())
            .collect(),
        ..Default::default()
    });
    let big = BigPool {
        accumulated: ratio(1, 1),
        relative: ratio(1, 1),
        relays: vec![RelayAccessPoint::Domain {
            name: "one.example.".into(),
            port: 3001,
        }],
    };
    let snapshot = PeerSnapshot {
        point: SnapshotPoint::Block {
            slot: 10,
            hash: vec![],
        },
        network_magic: 1,
        pools: vec![big],
    };
    let ledger = Imm {
        slot: Some(1),
        pools: vec![],
        reads: AtomicUsize::new(0),
    };
    let mut w = worker(UseLedgerPeers::Always, Some(snapshot), resolver);
    let (addrs, _) = w
        .request(Instant::now(), LedgerPeersKind::Big, 15, &ledger)
        .await
        .unwrap();
    assert_eq!(w.source(), Source::Snapshot);
    assert_eq!(
        addrs.len(),
        1,
        "15 picks of one domain, one address: {addrs:?}"
    );
}

/// cardano-node `Run.hs` `updateLedgerPeerSnapshot` on a SIGHUP
/// (`isStartup = False`): nothing is fatal. Unreadable, genesis point or
/// wrong magic: no snapshot, in either mode. Too old: refused, the current
/// one stays. Ledger peers off, or no file named: no snapshot.
#[test]
fn reload_snapshot_checks_match_update_ledger_peer_snapshot_off_startup() {
    let pool = r#"{ "accumulatedStake": 0.5, "relativeStake": 0.5, "relays": [ { "address": "1.2.3.4", "port": 1 } ] }"#;
    let reload = |text: Option<Result<String, String>>, ulp| {
        reload_peer_snapshot("peer-snapshot.json", text, ulp, 764824073)
    };
    let after = UseLedgerPeers::After;
    let good = || Some(Ok(snapshot_json(POINT, 764824073, pool)));
    assert!(matches!(
        reload(good(), after(1)),
        (PeerSnapshotReload::Set(Some(_)), None)
    ));
    assert!(matches!(
        reload(None, after(1)),
        (PeerSnapshotReload::Set(None), None)
    ));
    assert!(matches!(
        reload(good(), UseLedgerPeers::Dont),
        (PeerSnapshotReload::Set(None), None)
    ));
    for bad in [
        Some(Err("missing".to_string())),
        Some(Ok(snapshot_json(r#""origin""#, 764824073, pool))),
        Some(Ok(snapshot_json(POINT, 1, pool))),
    ] {
        assert!(matches!(
            reload(bad, after(1)),
            (PeerSnapshotReload::Set(None), Some(_))
        ));
    }
    assert!(matches!(
        reload(good(), after(200_803_836)),
        (
            PeerSnapshotReload::Keep(PeerSnapshotError::TooOld { .. }),
            None
        )
    ));
}

// ── aeson's acceptance, exactly ─────────────────────────────────────────────

fn one_pool(acc: &str, rel: &str, relay: &str) -> String {
    format!(r#"{{ "accumulatedStake": {acc}, "relativeStake": {rel}, "relays": [ {relay} ] }}"#)
}

const RELAY: &str = r#"{ "address": "1.2.3.4", "port": 1 }"#;

/// aeson 2.2.3.0 `FromJSON (Ratio a)` (L1708-1723): a number whose base-10
/// exponent (unnormalised: digits after the point count) is in
/// [-1024, 1024], or `{"numerator": n, "denominator": d}` of `Integer`s with
/// `d /= 0`.
#[test]
fn stakes_are_read_as_aesons_rational() {
    let stake =
        |acc: &str| parse_peer_snapshot(&snapshot_json(POINT, 1, &one_pool(acc, "0.5", RELAY)));
    let ok = |acc: &str| {
        stake(acc).unwrap_or_else(|e| panic!("{acc}: {e}")).pools[0]
            .accumulated
            .clone()
    };
    assert_eq!(ok(r#"{ "numerator": 1, "denominator": 2 }"#), ratio(1, 2));
    assert_eq!(ok(r#"{ "numerator": -3, "denominator": -6 }"#), ratio(1, 2));
    assert_eq!(
        ok(r#"{ "numerator": 1e2, "denominator": 4.0 }"#),
        ratio(25, 1)
    );
    assert_eq!(
        ok("1e1024"),
        BigRational::from_integer(num_traits::pow(BigInt::from(10), 1024))
    );
    // No bound but the exponent: 1200 digits, and the same with a fraction part.
    let long = "1".repeat(1200);
    assert_eq!(
        ok(&format!(
            r#"{{ "numerator": {long}, "denominator": {long}.0 }}"#
        )),
        ratio(1, 1)
    );
    // `10e1024` is 10 × 10^1024: exponent 1024, accepted.
    assert!(stake("10e1024").is_ok());
    assert!(stake("1e-1024").is_ok());
    for bad in [
        "1e1025",
        "0.5e-1024", // exponent -1025
        r#"{ "numerator": 1, "denominator": 0 }"#,
        r#"{ "numerator": 1.5, "denominator": 2 }"#,
        r#"{ "numerator": 1e1025, "denominator": 2 }"#,
        r#"{ "numerator": 1 }"#,
        r#""0.5""#,
    ] {
        assert!(stake(bad).is_err(), "{bad}");
    }
}

/// aeson's bounded integral instances (`Int`, `Word32`, `Word64`): any
/// spelling of an integral value in range.
#[test]
fn integers_are_read_as_aesons_bounded_integrals() {
    let pool = one_pool("0.5", "0.5", RELAY);
    let base = snapshot_json(POINT, 764824073, &pool);
    for version in ["23", "23.0", "2.3e1", "230e-1"] {
        let text = base.replace(
            "\"NodeToClientVersion\": 23",
            &format!("\"NodeToClientVersion\": {version}"),
        );
        assert!(parse_peer_snapshot(&text).is_ok(), "{version}");
    }
    for version in ["23.5", "\"23\"", "1e400"] {
        let text = base.replace(
            "\"NodeToClientVersion\": 23",
            &format!("\"NodeToClientVersion\": {version}"),
        );
        assert!(parse_peer_snapshot(&text).is_err(), "{version}");
    }
    let text = base.replace("764824073", "7.64824073e8");
    assert_eq!(parse_peer_snapshot(&text).unwrap().network_magic, 764824073);
    let text = base.replace("764824073", "4294967296"); // past Word32
    assert!(parse_peer_snapshot(&text).is_err());
    let text = base.replace("200803835", "2.00803835e8");
    assert_eq!(parse_peer_snapshot(&text).unwrap().slot(), Some(200803835));
    // The port is an `Int`: `3001.0` is 3001; a number past `Int`, or not
    // integral, fails the port parse and the relay is an SRV domain.
    let relays = |port: &str| {
        let relay = format!(r#"{{ "address": "relay.example", "port": {port} }}"#);
        parse_peer_snapshot(&snapshot_json(POINT, 1, &one_pool("0.5", "0.5", &relay)))
            .unwrap()
            .pools[0]
            .relays[0]
            .clone()
    };
    assert_eq!(
        relays("3001.0"),
        RelayAccessPoint::Domain {
            name: "relay.example.".into(),
            port: 3001
        }
    );
    for port in ["1e30", "3001.5", "9223372036854775808"] {
        assert_eq!(
            relays(port),
            RelayAccessPoint::SrvDomain {
                name: "relay.example.".into()
            },
            "{port}"
        );
    }
    // `fromIntegral :: Int -> PortNumber` wraps.
    assert_eq!(
        relays("65537"),
        RelayAccessPoint::Domain {
            name: "relay.example.".into(),
            port: 1
        }
    );
}

// ── SRV weights are Word16 ───────────────────────────────────────────────────

/// `aggregate` sums the weights as `Word16`: with weights 65535, 1, 1 the
/// running sums are 65535, 0, 1, the bound is 1, and the first record (the
/// heaviest) is never drawn.
#[test]
fn srv_weight_sums_wrap_as_word16() {
    let mut r = rng();
    let mut seen = std::collections::BTreeMap::new();
    for _ in 0..400 {
        let t = choose_srv_target(
            &mut r,
            vec![srv(1, 65535, 1, "a"), srv(1, 1, 1, "b"), srv(1, 1, 1, "c")],
        )
        .unwrap();
        *seen.entry(t.target).or_insert(0) += 1;
    }
    assert!(!seen.contains_key("a"), "{seen:?}");
    assert!(seen.contains_key("b") && seen.contains_key("c"), "{seen:?}");
}

// ── A and AAAA ───────────────────────────────────────────────────────────────

/// The queries follow the node's bound socket: an IPv4 node asks A only.
#[tokio::test]
async fn an_ipv4_node_asks_a_only() {
    let script = Arc::new(Script {
        ips: vec![
            "198.18.5.6".parse().unwrap(),
            "2001:db8::6".parse().unwrap(),
        ],
        ..Default::default()
    });
    let limits = DnsLimits {
        lookup_type: DnsLookupType::for_listen_addr(addr("0.0.0.0:3001")),
        ..DnsLimits::default()
    };
    let out = resolve_ledger_peers(
        script.clone(),
        vec![RelayAccessPoint::Domain {
            name: "d.example".into(),
            port: 1,
        }],
        limits,
        &mut rng(),
    )
    .await;
    let addrs: Vec<_> = out.into_values().flatten().collect();
    assert_eq!(addrs, vec![addr("198.18.5.6:1")]);
    assert_eq!(script.aaaa_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        DnsLookupType::for_listen_addr(addr("[::]:3001")),
        DnsLookupType::AaaaOnly
    );
}

/// Both queries, each with its own timeout: an AAAA query that never
/// answers loses only its own answers; the A answers are kept, at 3 s.
#[tokio::test(start_paused = true)]
async fn a_hung_aaaa_query_keeps_the_a_answers() {
    let script = Arc::new(Script {
        ips: vec!["198.18.5.7".parse().unwrap()],
        aaaa_hangs: true,
        ..Default::default()
    });
    let start = tokio::time::Instant::now();
    let out = resolve_ledger_peers(
        script.clone(),
        vec![RelayAccessPoint::Domain {
            name: "d.example".into(),
            port: 1,
        }],
        DnsLimits::default(),
        &mut rng(),
    )
    .await;
    let addrs: Vec<_> = out.into_values().flatten().collect();
    assert_eq!(addrs, vec![addr("198.18.5.7:1")]);
    assert_eq!(start.elapsed(), Duration::from_secs(3));
    assert_eq!(script.aaaa_calls.load(Ordering::SeqCst), 1);
}

/// The draw is on [0, 0.9] (`pickPeers`: `x = r % maxBound * 0.9`): with a
/// pool ending exactly at 0.9 of the stake and one after it, every draw is
/// at most 0.9, so `lookupGE` always finds the first and never the second.
/// A draw on [0, 1] would pick the second about one time in ten.
#[test]
fn the_draw_never_passes_ninety_percent() {
    let mut big = BigPeerMap::new();
    big.insert(
        ratio(9, 10),
        vec![RelayAccessPoint::Address(addr("198.18.0.1:1"))],
    );
    big.insert(
        ratio(1, 1),
        vec![RelayAccessPoint::Address(addr("198.18.0.2:1"))],
    );
    let maps = SourceMaps {
        all: big.clone(),
        big,
        cached_slot: None,
    };
    let picks = pick_ledger_peers(&mut rng(), &maps, LedgerPeersKind::Big, 5000);
    assert_eq!(picks.len(), 5000);
    assert!(picks
        .iter()
        .all(|p| *p == RelayAccessPoint::Address(addr("198.18.0.1:1"))));
}
