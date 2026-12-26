//! Which peers a decision of the governor takes: the pick policies of
//! ouroboros-network 2.1.1.0 `Diffusion/Policies.hs`
//! (`simplePeerSelectionPolicy`) and cardano-diffusion 1.4.1.0
//! `Cardano/Network/Diffusion/Policies.hs`
//! (`simpleChurnModePeerSelectionPolicy`).
//!
//! Each function orders the peers a decision may take, the first to be taken
//! first. Promotions, demotions to cold and the forgetting of cold peers are
//! drawn at random. Only the demotion of a hot peer goes by what the peer did
//! for us. Neither latency nor age counts anywhere: a peer that is near and does
//! nothing useful has no advantage.

use std::collections::HashSet;
use std::net::SocketAddr;

use rand::Rng;

use super::manager::{PeerInfo, PeerManager, PeerSource, PeerState};
use super::metrics::HotScore;

/// `addRand` and the `sortOn` that follows it (L175-267): each peer draws a
/// number, `scale` changes it, and the lowest goes first.
fn draw(available: Vec<SocketAddr>, scale: impl Fn(&SocketAddr, u32) -> u32) -> Vec<SocketAddr> {
    let mut rng = rand::rng();
    let mut drawn: Vec<(u32, SocketAddr)> = available
        .into_iter()
        .map(|addr| (scale(&addr, rng.random()), addr))
        .collect();
    drawn.sort_unstable();
    drawn.into_iter().map(|(_, addr)| addr).collect()
}

fn is_tepid(peer_manager: &PeerManager, addr: &SocketAddr) -> bool {
    peer_manager.get_peer(addr).is_some_and(PeerInfo::is_tepid)
}

/// Cold peers to connect to (`simplePromotionPolicy`, L214-223).
pub fn cold_promotion_order(available: Vec<SocketAddr>) -> Vec<SocketAddr> {
    draw(available, |_, r| r)
}

/// Warm peers to make hot (`warmPromotionPolicy`, L201-212): one that our
/// governor demoted from hot before is less likely to be taken.
pub fn warm_promotion_order(
    peer_manager: &PeerManager,
    available: Vec<SocketAddr>,
) -> Vec<SocketAddr> {
    draw(available, |addr, r| {
        if is_tepid(peer_manager, addr) {
            r
        } else {
            r / 4
        }
    })
}

/// Warm peers to close (`warmDemotionPolicy`, L175-186): one that our governor
/// demoted from hot before is more likely to be taken.
pub fn warm_demotion_order(
    peer_manager: &PeerManager,
    available: Vec<SocketAddr>,
) -> Vec<SocketAddr> {
    draw(available, |addr, r| {
        if is_tepid(peer_manager, addr) {
            r / 2
        } else {
            r
        }
    })
}

/// Cold peers to forget (`coldForgetPolicy`, L189-199): the more often one has
/// failed, the more likely it is taken.
pub fn cold_forget_order(
    peer_manager: &PeerManager,
    available: Vec<SocketAddr>,
) -> Vec<SocketAddr> {
    draw(available, |addr, r| {
        let failures = peer_manager.get_peer(addr).map_or(0, |p| p.failure_count);
        r / failures.saturating_add(1)
    })
}

/// Hot peers to demote (`mkHotDemotionPolicy`, L120-143), the lowest score first.
///
/// * At the tip the score is the number of headers and blocks that the peer was
///   the first to deliver (`deadlineHotScores`, L104-111).
/// * While syncing it is the number of bytes fetched from the peer
///   ([`PeerInfo::fetchyness_bytes`], #909; `simpleChurnModePeerSelectionPolicy`,
///   L31-50). The one peer that serves the blocks has by far the most, so it goes
///   last. Its latency is the worst of all meanwhile, as its keepalive waits
///   behind its own blocks.
///
/// Equal scores: see [`HotScore`], and then at random. The score comes with each
/// peer, for the log.
pub fn hot_demotion_order(
    peer_manager: &PeerManager,
    bulk_sync: bool,
    available: Vec<SocketAddr>,
) -> Vec<(SocketAddr, HotScore)> {
    let scores: Vec<(HotScore, SocketAddr)> = if bulk_sync {
        let joined = peer_manager.metrics().joined_at();
        available
            .into_iter()
            .map(|addr| {
                let bytes = peer_manager.get_fetchyness_bytes(&addr);
                ((bytes, joined.get(&addr).copied()), addr)
            })
            .collect()
    } else {
        let scores = peer_manager.metrics().deadline_scores();
        available
            .into_iter()
            .map(|addr| (scores.get(&addr).copied().unwrap_or_default(), addr))
            .collect()
    };
    let mut rng = rand::rng();
    let mut ranked: Vec<(HotScore, u32, SocketAddr)> = scores
        .into_iter()
        .map(|(score, addr)| (score, rng.random(), addr))
        .collect();
    ranked.sort_unstable();
    ranked
        .into_iter()
        .map(|(score, _, addr)| (addr, score))
        .collect()
}

/// The peers in `state` that are neither in `exclude` nor from the topology file:
/// the churn takes none of those out. A local root that a reload took out of the file is
/// a peer like any other: cardano-node spares the members of the current local root
/// groups only (ouroboros-network 2.1.1.0 `Governor/EstablishedPeers.hs`
/// `aboveTargetOther`, `LocalRootPeers.keysSet`).
fn churnable(
    peer_manager: &PeerManager,
    state: PeerState,
    exclude: &HashSet<SocketAddr>,
) -> Vec<SocketAddr> {
    let mut peers = peer_manager.peers_in_state(state);
    peers.retain(|addr| {
        !exclude.contains(addr)
            && peer_manager
                .get_peer(addr)
                .is_some_and(|info| info.source != PeerSource::Topology || info.former_local_root)
    });
    peers
}

/// The hot peer that the churn demotes ([`hot_demotion_order`]).
///
/// The caller names the peer that holds the BlockFetch slot in `exclude`: one that
/// has just been promoted and has claimed the slot has delivered nothing yet, so
/// its score does not protect it (#909).
pub fn select_worst_hot(
    peer_manager: &PeerManager,
    bulk_sync: bool,
    exclude: &HashSet<SocketAddr>,
) -> Option<(SocketAddr, HotScore)> {
    let available = churnable(peer_manager, PeerState::Hot, exclude);
    let order = hot_demotion_order(peer_manager, bulk_sync, available);
    order.first().copied()
}

/// The warm peer that the churn closes ([`warm_demotion_order`]).
pub fn select_warm_to_demote(
    peer_manager: &PeerManager,
    exclude: &HashSet<SocketAddr>,
) -> Option<SocketAddr> {
    let available = churnable(peer_manager, PeerState::Warm, exclude);
    let order = warm_demotion_order(peer_manager, available);
    order.first().copied()
}

/// Up to `count` cold peers that the churn forgets ([`cold_forget_order`]).
///
/// The caller names the big ledger peers in `exclude`, so that nobody pushes them
/// out by filling the cold set (#879).
pub fn select_cold_to_forget(
    peer_manager: &PeerManager,
    count: usize,
    exclude: &HashSet<SocketAddr>,
) -> Vec<SocketAddr> {
    let available = churnable(peer_manager, PeerState::Cold, exclude);
    let mut order = cold_forget_order(peer_manager, available);
    order.truncate(count);
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), port)
    }

    fn peers(state: PeerState, addrs: &[SocketAddr]) -> PeerManager {
        let mut pm = PeerManager::new();
        for addr in addrs {
            pm.add_peer(*addr, PeerSource::Ledger);
            if state != PeerState::Cold {
                pm.promote_to_warm(addr);
            }
            if state == PeerState::Hot {
                pm.promote_to_hot(addr);
            }
        }
        pm
    }

    fn addrs(ranked: Vec<(SocketAddr, HotScore)>) -> Vec<SocketAddr> {
        ranked.into_iter().map(|(addr, _)| addr).collect()
    }

    fn worst_hot(
        pm: &PeerManager,
        bulk_sync: bool,
        exclude: &HashSet<SocketAddr>,
    ) -> Option<SocketAddr> {
        select_worst_hot(pm, bulk_sync, exclude).map(|(addr, _)| addr)
    }

    /// How often `first` is taken first in 4000 draws, in percent.
    fn percent(first: SocketAddr, order: impl Fn() -> Vec<SocketAddr>) -> f64 {
        let hits = (0..4000).filter(|_| order()[0] == first).count();
        hits as f64 / 40.0
    }

    /// Ten standard deviations of a fair coin over 4000 draws are 8 percent.
    fn assert_about(measured: f64, expected: f64) {
        assert!(
            (measured - expected).abs() < 8.0,
            "{measured} percent, expected {expected}"
        );
    }

    /// A near peer is promoted, demoted and forgotten as often as a far one, and one
    /// that we have known for long as often as a new one.
    #[test]
    fn neither_latency_nor_age_counts() {
        let (near, far) = (test_addr(1), test_addr(2));
        let both = || vec![near, far];
        let mut pm = peers(PeerState::Warm, &[near, far]);
        pm.get_peer_mut(&near).unwrap().update_latency(1.0);
        pm.get_peer_mut(&far).unwrap().update_latency(5_000.0);
        pm.get_peer_mut(&near).unwrap().discovered_at -= Duration::from_secs(60);
        assert_about(percent(near, || cold_promotion_order(both())), 50.0);
        assert_about(percent(near, || warm_promotion_order(&pm, both())), 50.0);
        assert_about(percent(near, || warm_demotion_order(&pm, both())), 50.0);
        assert_about(percent(near, || cold_forget_order(&pm, both())), 50.0);
        for bulk_sync in [false, true] {
            let order = || addrs(hot_demotion_order(&pm, bulk_sync, both()));
            assert_about(percent(near, order), 50.0);
        }
    }

    /// The odds that `Diffusion/Policies.hs` states: 1 to 8 for promotion (L240-243)
    /// and 3 to 4 for demotion (L175-177). They end when the peer has been cold.
    #[test]
    fn a_peer_demoted_from_hot_is_tepid_until_it_was_cold() {
        let (tepid, other) = (test_addr(1), test_addr(2));
        let both = || vec![tepid, other];
        let mut pm = peers(PeerState::Hot, &[tepid, other]);
        pm.set_tepid(&tepid);
        pm.demote_to_warm(&tepid);
        pm.demote_to_warm(&other);
        assert_about(percent(tepid, || warm_promotion_order(&pm, both())), 12.5);
        assert_about(percent(tepid, || warm_demotion_order(&pm, both())), 75.0);

        pm.demote_to_cold(&tepid);
        pm.promote_to_warm(&tepid);
        assert_about(percent(tepid, || warm_promotion_order(&pm, both())), 50.0);
        assert_about(percent(tepid, || warm_demotion_order(&pm, both())), 50.0);
    }

    /// Three failures divide the number by four: it is the lower one in 7 of 8 draws.
    #[test]
    fn a_cold_peer_that_failed_is_more_likely_forgotten() {
        let (failed, other) = (test_addr(1), test_addr(2));
        let mut pm = peers(PeerState::Cold, &[failed, other]);
        pm.get_peer_mut(&failed).unwrap().failure_count = 3;
        let order = || cold_forget_order(&pm, vec![failed, other]);
        assert_about(percent(failed, order), 87.5);
    }

    /// At the tip: the silent peers first, then those that deliver but never first,
    /// the older before the newer, then by the number of first deliveries.
    #[test]
    fn at_the_tip_a_hot_peer_goes_by_what_it_delivered_first() {
        let [silent, old, new, some, most] = [1, 2, 3, 4, 5].map(test_addr);
        let mut pm = peers(PeerState::Hot, &[silent, old, new, some, most]);
        // The best latency does not save the silent one, nor does the worst harm.
        pm.get_peer_mut(&silent).unwrap().update_latency(1.0);
        pm.get_peer_mut(&most).unwrap().update_latency(5_000.0);
        // Bytes do not count here.
        pm.record_fetched_bytes(&silent, 1 << 30);
        let (first, later) = (Instant::now(), Instant::now() + Duration::from_secs(1));
        let metrics = pm.metrics();
        metrics.header_delivered(most, 10, first);
        metrics.header_delivered(old, 10, later);
        metrics.header_delivered(some, 11, first);
        metrics.header_delivered(new, 11, later);
        metrics.block_delivered(most, 10, first);
        for _ in 0..50 {
            let available = vec![most, new, silent, some, old];
            assert_eq!(
                addrs(hot_demotion_order(&pm, false, available)),
                [silent, old, new, some, most]
            );
        }
    }

    #[test]
    fn a_peer_of_the_topology_file_is_not_forgotten() {
        let mut pm = PeerManager::new();
        pm.add_peer(test_addr(3001), PeerSource::Topology);
        pm.get_peer_mut(&test_addr(3001)).unwrap().failure_count = 1_000;
        for port in 3002..3005 {
            pm.add_peer(test_addr(port), PeerSource::Dns);
        }
        assert_eq!(select_cold_to_forget(&pm, 2, &HashSet::new()).len(), 2);
        let all = select_cold_to_forget(&pm, 9, &HashSet::new());
        assert_eq!(all.len(), 3);
        assert!(!all.contains(&test_addr(3001)));
    }

    /// #879: a big-ledger peer in the `exclude` set must never be selected for
    /// cold-churn eviction, even with the most failures.
    #[test]
    fn a_big_ledger_peer_is_not_forgotten() {
        let mut pm = PeerManager::new();
        // BLP with the most failures — must still be protected.
        pm.add_peer(test_addr(4001), PeerSource::Ledger);
        pm.get_peer_mut(&test_addr(4001)).unwrap().failure_count = 1_000;
        pm.add_peer(test_addr(4002), PeerSource::Dns);

        let mut blp = std::collections::HashSet::new();
        blp.insert(test_addr(4001));

        let evict = select_cold_to_forget(&pm, 5, &blp);
        assert!(
            !evict.contains(&test_addr(4001)),
            "big-ledger peer must be excluded from cold churn"
        );
        assert!(evict.contains(&test_addr(4002)));
    }

    #[test]
    fn select_worst_hot_excludes_topology() {
        let mut pm = PeerManager::new();
        // The topology peer never delivered anything, so it would go first.
        pm.add_peer(test_addr(3001), PeerSource::Topology);
        pm.promote_to_warm(&test_addr(3001));
        pm.promote_to_hot(&test_addr(3001));

        pm.add_peer(test_addr(3002), PeerSource::Ledger);
        pm.promote_to_warm(&test_addr(3002));
        pm.promote_to_hot(&test_addr(3002));

        pm.metrics()
            .header_delivered(test_addr(3002), 1, Instant::now());

        let worst = worst_hot(&pm, false, &std::collections::HashSet::new()).unwrap();
        assert_eq!(worst, test_addr(3002)); // Not the topology peer
    }

    /// #909: while bulk-syncing, hot demotion must rank by `fetchynessBytes`
    /// ascending — the peer that actually served blocks is last, even though its
    /// keepalive RTT is the worst of the set because its pings ride the saturated
    /// bulk-transfer connection.
    #[test]
    fn bulk_sync_hot_demotion_spares_the_busy_fetcher() {
        let mut pm = PeerManager::new();
        let fetcher = test_addr(3001);
        let idle = test_addr(3002);
        for a in [fetcher, idle] {
            pm.add_peer(a, PeerSource::Ledger);
            pm.promote_to_warm(&a);
            pm.promote_to_hot(&a);
        }
        // The fetcher looks TERRIBLE by latency (its pings queue behind its own
        // 2048-block payload stream) but has delivered every byte.
        pm.get_peer_mut(&fetcher).unwrap().update_latency(2_000.0);
        pm.record_fetched_bytes(&fetcher, 40 * 1024 * 1024);
        // The idle peer has a pristine RTT and has fetched nothing.
        pm.get_peer_mut(&idle).unwrap().update_latency(20.0);

        let empty = std::collections::HashSet::new();
        assert_eq!(
            worst_hot(&pm, true, &empty),
            Some(idle),
            "bulk-sync mode must demote the peer that fetched nothing, not the \
             downloader (Haskell simpleChurnModePeerSelectionPolicy)"
        );
    }

    /// #909: the churn-rotation path must honour the fetch-slot exclusion —
    /// previously only Topology peers were spared here, so a rotation could
    /// evict the live downloader between batches.
    #[test]
    fn select_worst_hot_honours_the_fetch_slot_exclusion() {
        let mut pm = PeerManager::new();
        let holder = test_addr(3001);
        let other = test_addr(3002);
        for a in [holder, other] {
            pm.add_peer(a, PeerSource::Ledger);
            pm.promote_to_warm(&a);
            pm.promote_to_hot(&a);
        }
        // `holder` has no samples at all (just promoted + claimed the slot), so
        // fetchyness cannot protect it — only the exclusion can.
        pm.record_fetched_bytes(&other, 1024);

        let empty = std::collections::HashSet::new();
        assert_eq!(worst_hot(&pm, true, &empty), Some(holder));

        let mut excluded = std::collections::HashSet::new();
        excluded.insert(holder);
        assert_eq!(worst_hot(&pm, true, &excluded), Some(other));
    }

    /// The fetchyness window sums deliveries and ignores empty ranges.
    #[test]
    fn fetchyness_bytes_sums_the_window() {
        let mut peer = PeerInfo::new(PeerSource::Ledger);
        assert_eq!(peer.fetchyness_bytes(), 0);
        peer.record_fetched_bytes(1_000);
        peer.record_fetched_bytes(2_500);
        peer.record_fetched_bytes(0); // empty range contributes nothing
        assert_eq!(peer.fetchyness_bytes(), 3_500);
    }

    #[test]
    fn a_warm_peer_of_the_topology_file_is_not_churned() {
        let mut pm = PeerManager::new();
        pm.add_peer(test_addr(3001), PeerSource::Topology);
        pm.promote_to_warm(&test_addr(3001));

        pm.add_peer(test_addr(3002), PeerSource::Ledger);
        pm.promote_to_warm(&test_addr(3002));

        for _ in 0..50 {
            let taken = select_warm_to_demote(&pm, &HashSet::new());
            assert_eq!(taken, Some(test_addr(3002)));
        }
    }
}
