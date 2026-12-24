//! Whether our own state is what ends every ChainSync session.
//!
//! A header that our own chain cannot judge ends its session without blame
//! (`OwnChainStalled`), and the peer is asked again two minutes later. If it is so with
//! every peer, or with several, and our chain stands still, then the node waits for
//! something that will not come, and only the operator can help. cardano-node has no such
//! notice; ours only writes a log line.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::time::Instant;

use super::header_refusal::{MOST, NOBODY_LEFT, SEVERAL, TELL_AGAIN};

#[derive(Debug, Default)]
pub(crate) struct StalledSessions {
    /// The peers whose session our own state ended since a block was last applied.
    peers: HashSet<SocketAddr>,
    ended: u64,
    /// When the first and the last of these sessions ended.
    ends: Option<(Instant, Instant)>,
    told: Option<Instant>,
}

impl StalledSessions {
    /// The session with `peer` ended as `OwnChainStalled`.
    pub(crate) fn ended(&mut self, peer: SocketAddr, now: Instant) {
        // An earlier trouble that is over: the network was quiet since.
        if self
            .ends
            .is_some_and(|(_, last)| now.duration_since(last) >= TELL_AGAIN)
        {
            self.block_applied();
        }
        self.ended += 1;
        self.ends = Some((self.ends.map_or(now, |(first, _)| first), now));
        if self.peers.len() < MOST {
            self.peers.insert(peer);
        }
    }

    /// Our chain moves. A header that passes says less: a ledger that stands still judges
    /// those just after its tip and no others, and every new session begins with them.
    pub(crate) fn block_applied(&mut self) {
        *self = Self::default();
    }

    /// Whether the operator is to be told: how many sessions ended so, with how many peers,
    /// and in what time. `sessions` are the peers we follow now. One that did not end so can
    /// be an honest peer with nothing new to send; then it takes [`SEVERAL`] addresses.
    /// Without any followed peer one is enough: a producer with a single relay.
    ///
    /// Sessions have to end so again after [`NOBODY_LEFT`], and to go on doing it. A trouble
    /// that passes ends them once. That no block comes after it is no sign of anything: the
    /// network can be quiet.
    pub(crate) fn look<'a>(
        &mut self,
        mut sessions: impl Iterator<Item = &'a SocketAddr>,
        now: Instant,
    ) -> Option<(u64, usize, Duration)> {
        let (first, last) = self.ends?;
        let time = last.duration_since(first);
        let over = now.duration_since(last) >= TELL_AGAIN;
        let due = self
            .told
            .is_none_or(|told| now.duration_since(told) >= TELL_AGAIN);
        if time < NOBODY_LEFT || over || !due {
            return None;
        }
        let addresses: HashSet<IpAddr> = self.peers.iter().map(SocketAddr::ip).collect();
        if addresses.len() < SEVERAL && !sessions.all(|peer| self.peers.contains(peer)) {
            return None;
        }
        self.told = Some(now);
        Some((self.ended, self.peers.len(), time))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8) -> SocketAddr {
        ([192, 0, 2, n], 3001).into()
    }

    /// The seconds from one end to the next: the peer is asked again after two minutes, and
    /// its header waits for five.
    const ROUND: u64 = 420;

    /// Two relays, or three of many peers, whose sessions end by our own state again and
    /// again: one notice at the second round, the next after ten minutes. A peer that is
    /// followed and has nothing to send holds it back with two, and not with three.
    #[test]
    fn a_node_whose_own_state_ends_the_sessions_says_so() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        for (ended, followed, told) in [
            (1, vec![], true),
            (2, vec![], true),
            // They are asked again.
            (2, vec![peer(1), peer(2)], true),
            (2, vec![peer(1), peer(9)], false),
            (3, vec![peer(1), peer(9)], true),
        ] {
            let mut watch = StalledSessions::default();
            let mut notices = Vec::new();
            for secs in (0..5 * ROUND).step_by(2) {
                if secs % ROUND == 0 {
                    (1..=ended).for_each(|n| watch.ended(peer(n), at(secs)));
                }
                if watch.look(followed.iter(), at(secs)).is_some() {
                    notices.push(secs);
                }
            }
            let expected: &[u64] = if told { &[420, 1_020, 1_620] } else { &[] };
            assert_eq!(notices, expected, "{ended} ended, {followed:?} followed");
        }
    }

    /// No session ended so: a node before the first block of its chain, or with peers that
    /// have nothing to send. Or each ended so once, and the network is quiet after it. Or
    /// they did for long, and no more.
    #[test]
    fn a_quiet_network_raises_nothing() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let peers = [1, 2, 3].map(peer);
        for rounds in [0, 1] {
            let mut watch = StalledSessions::default();
            for _ in 0..rounds {
                peers.iter().for_each(|p| watch.ended(*p, at(0)));
            }
            for secs in (0..20_000).step_by(2) {
                assert_eq!(watch.look(peers.iter(), at(secs)), None, "{rounds}");
                assert_eq!(watch.look([].iter(), at(secs)), None, "{rounds}");
            }
        }
        let mut watch = StalledSessions::default();
        watch.ended(peer(1), at(0));
        watch.ended(peer(1), at(ROUND));
        assert!(watch.look([].iter(), at(ROUND)).is_some(), "control");
        for secs in (ROUND..20_000).step_by(2) {
            assert_eq!(watch.look([].iter(), at(secs)), None, "the trouble is over");
        }

        // Three quiet hours, and one more end: it is the first of a new count.
        let late = 20_000;
        watch.ended(peer(2), at(late));
        for secs in (late..late + ROUND).step_by(2) {
            assert_eq!(watch.look([].iter(), at(secs)), None, "one late end");
        }
        watch.ended(peer(2), at(late + ROUND));
        let expected = (2, 1, Duration::from_secs(ROUND));
        assert_eq!(watch.look([].iter(), at(late + ROUND)), Some(expected));
    }

    /// An applied block ends it, and the time starts anew.
    #[test]
    fn a_node_that_goes_on_says_nothing() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut watch = StalledSessions::default();
        watch.ended(peer(1), at(0));
        watch.block_applied();
        watch.ended(peer(1), at(400));
        assert_eq!(watch.look([].iter(), at(400)), None);
        watch.ended(peer(1), at(700));
        let time = Duration::from_secs(300);
        assert_eq!(watch.look([].iter(), at(700)), Some((2, 1, time)));
    }
}
