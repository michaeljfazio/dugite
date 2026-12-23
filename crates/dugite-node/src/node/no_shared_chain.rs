//! Whether every peer that we try is on another chain.
//!
//! A peer that has none of our last k blocks is given up (`ForkTooDeep`) and asked
//! again two minutes later. That is ordinary for one peer. If it is all of them, for
//! minutes, then either we or they are on the wrong chain, and nobody but the operator
//! can tell which. cardano-node has no such notice; ours only writes a log line, as no
//! number of peers proves anything about our chain.

use std::time::{Duration, Instant};

/// How long no peer has to share our chain before we say so, and the time between two
/// notices. More than twice the delay after which a peer is asked again.
pub(crate) const NOTICE_AFTER: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(crate) struct NoSharedChain {
    /// `ForkTooDeep` ends that were seen so far.
    seen: u64,
    /// The first and the last such end since a peer shared our chain, and how many.
    ends: Option<(Instant, Instant, u64)>,
    noticed: Option<Instant>,
}

impl NoSharedChain {
    /// Look at the number of sessions that ended with `ForkTooDeep` since the start,
    /// and at whether we follow any peer. `Some(sessions, for how long)`: a notice is
    /// due.
    pub(crate) fn look(
        &mut self,
        fork_too_deep: u64,
        follows_a_peer: bool,
        now: Instant,
    ) -> Option<(u64, Duration)> {
        let new = fork_too_deep.saturating_sub(self.seen);
        self.seen = fork_too_deep;
        if follows_a_peer {
            self.ends = None;
            self.noticed = None;
            return None;
        }
        if new > 0 {
            let (first, _, count) = self.ends.unwrap_or((now, now, 0));
            self.ends = Some((first, now, count + new));
        }
        let (first, last, count) = self.ends?;
        // No peer was asked lately: we know nothing.
        if now.duration_since(last) >= NOTICE_AFTER {
            self.ends = None;
            return None;
        }
        let since = now.duration_since(first);
        let due = self
            .noticed
            .is_none_or(|at| now.duration_since(at) >= NOTICE_AFTER);
        if since < NOTICE_AFTER || !due {
            return None;
        }
        self.noticed = Some(now);
        Some((count, since))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Looks every two seconds from second `from` to `to`, with a new end every
    /// `every` seconds. Returns the seconds of the notices.
    fn notices(
        watch: &mut NoSharedChain,
        start: Instant,
        (from, to): (u64, u64),
        every: u64,
        follows: bool,
    ) -> Vec<u64> {
        let at = |s| start + Duration::from_secs(s);
        (from..to)
            .step_by(2)
            .filter(|&s| {
                let ended = watch.seen + u64::from(s % every == 0);
                watch.look(ended, follows, at(s)).is_some()
            })
            .collect()
    }

    #[test]
    fn a_notice_comes_when_no_peer_shares_our_chain_for_minutes() {
        let start = Instant::now();
        let mut watch = NoSharedChain::default();
        assert_eq!(
            notices(&mut watch, start, (0, 1_000), 120, false),
            [300, 600, 900]
        );
        // One peer that shares it is enough, and the time starts anew after it.
        assert_eq!(
            notices(&mut watch, start, (1_000, 2_000), 120, true),
            Vec::<u64>::new()
        );
        // The first end after second 2000 is at 2040.
        assert_eq!(
            notices(&mut watch, start, (2_000, 2_400), 120, false),
            [2_340]
        );
    }

    #[test]
    fn one_end_long_ago_is_no_notice() {
        let start = Instant::now();
        let mut watch = NoSharedChain::default();
        assert_eq!(
            notices(&mut watch, start, (0, 5_000), 10_000, false),
            Vec::<u64>::new()
        );
        // Nor does it count when the next one comes.
        let later = start + Duration::from_secs(5_000);
        assert_eq!(watch.look(watch.seen + 1, false, later), None);
        let sum = watch.look(watch.seen + 1, false, later + Duration::from_secs(299));
        assert_eq!(sum, None);
        let sum = watch.look(watch.seen, false, later + NOTICE_AFTER);
        assert_eq!(sum, Some((2, NOTICE_AFTER)));
    }
}
