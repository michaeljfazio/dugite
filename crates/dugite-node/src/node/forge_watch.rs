//! What a block producer's operator has to be told before blocks are lost: that the KES key
//! runs out, that it cannot sign, and that the pool cannot lead a slot at all.
//!
//! The leadership check decides none of this here. These types only say WHEN a line is due,
//! so that each is written once (or at a bounded rate) and not in every slot.

use std::time::Duration;

use tokio::time::Instant;

use crate::metrics::KesPeriods;

/// From this many KES periods left on, the key's end is warned of. cardano-node's forge state
/// info becomes a Warning there (ouroboros-consensus 5.5.0.0, `Tracing/KESInfo.hs` L222-233).
pub(crate) const KES_WARN_PERIODS: u64 = 7;

/// A key that cannot sign is an error in every slot for cardano-node. Here it is repeated at
/// this interval.
pub(crate) const KES_ERROR_REPEAT: Duration = Duration::from_secs(600);

/// What is to be said of the KES key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KesNotice {
    /// The operational certificate starts in a later period: no block until then.
    NotYetValid,
    /// The key has no period left: no block until it is replaced.
    Expired,
    /// The last period in which the key signs has begun.
    LastPeriod,
    /// This many periods are left, the current one included.
    ExpiresSoon { remaining: u64 },
}

impl KesNotice {
    /// `None` for a key with more than [`KES_WARN_PERIODS`] periods left.
    pub(crate) fn of(kes: &KesPeriods) -> Option<Self> {
        if kes.current < kes.start {
            Some(Self::NotYetValid)
        } else if kes.remaining == 0 {
            Some(Self::Expired)
        } else if kes.remaining == 1 {
            Some(Self::LastPeriod)
        } else if kes.remaining <= KES_WARN_PERIODS {
            Some(Self::ExpiresSoon {
                remaining: kes.remaining,
            })
        } else {
            None
        }
    }

    /// The node makes no block in this state.
    pub(crate) fn cannot_forge(self) -> bool {
        matches!(self, Self::NotYetValid | Self::Expired)
    }
}

/// Remembers what was last said of the KES key.
#[derive(Debug, Default)]
pub(crate) struct KesWatch {
    said: Option<(KesNotice, Instant)>,
}

impl KesWatch {
    /// The notice to write now, if one is due: a new one at once (so once per KES period
    /// while few are left, and once when the last begins), and one for a key that cannot
    /// sign again every [`KES_ERROR_REPEAT`].
    pub(crate) fn observe(&mut self, kes: &KesPeriods, now: Instant) -> Option<KesNotice> {
        let Some(notice) = KesNotice::of(kes) else {
            self.said = None;
            return None;
        };
        let due = match self.said {
            Some((said, at)) if said == notice => {
                notice.cannot_forge() && now.saturating_duration_since(at) >= KES_ERROR_REPEAT
            }
            _ => true,
        };
        if !due {
            return None;
        }
        self.said = Some((notice, now));
        Some(notice)
    }

    /// The node has no forging key (any more): the next key starts anew.
    pub(crate) fn forget(&mut self) {
        self.said = None;
    }

    /// The notice last written, for a key that still has one.
    #[cfg(test)]
    pub(crate) fn last(&self) -> Option<KesNotice> {
        self.said.map(|(notice, _)| notice)
    }
}

/// Why the pool can lead no slot of an epoch, whatever the VRF says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CannotLead {
    /// The ledger has no stake distribution for the slot's epoch yet.
    NoStakeDistribution,
    /// The pool is not registered on this chain: it never was, or it has retired.
    NotRegistered,
    /// The pool is registered and has no stake in the distribution of the slot's epoch:
    /// nothing was delegated to it, or the delegation is not two epoch boundaries old.
    NoStake,
}

impl CannotLead {
    /// `None` for a pool with stake.
    pub(crate) fn of(pool_stake: u64, total_active_stake: u128, registered: bool) -> Option<Self> {
        if total_active_stake == 0 {
            Some(Self::NoStakeDistribution)
        } else if pool_stake > 0 {
            None
        } else if registered {
            Some(Self::NoStake)
        } else {
            Some(Self::NotRegistered)
        }
    }

    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::NoStakeDistribution => "the ledger has no stake distribution for this epoch yet",
            Self::NotRegistered => {
                "the pool is not registered on this chain: it never was, or it has retired"
            }
            Self::NoStake => {
                "the pool is registered and has no stake in this epoch's distribution: a \
                 delegation counts from the second epoch boundary after it"
            }
        }
    }
}

/// What changed for the pool between two leadership checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeadChange {
    /// It cannot lead, for a reason not yet given.
    Cannot(CannotLead),
    /// It was said that it cannot lead, and now it can.
    CanAgain,
}

/// Remembers the reason last given for a pool that cannot lead.
#[derive(Debug, Default)]
pub(crate) struct LeadWatch {
    said: Option<CannotLead>,
}

impl LeadWatch {
    /// What is to be said now: a reason once, and again only when it changes.
    pub(crate) fn observe(&mut self, now: Option<CannotLead>) -> Option<LeadChange> {
        if self.said == now {
            return None;
        }
        self.said = now;
        Some(now.map_or(LeadChange::CanAgain, LeadChange::Cannot))
    }

    /// The reason last given, while it holds.
    #[cfg(test)]
    pub(crate) fn last(&self) -> Option<CannotLead> {
        self.said
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mainnet's and preprod's.
    const SLOTS_PER_KES_PERIOD: u64 = 129_600;
    const MAX_KES_EVOLUTIONS: u64 = 62;
    /// The period the certificate of these tests starts in.
    const START: u64 = 400;

    fn periods_at(slot: u64) -> KesPeriods {
        KesPeriods::at(slot, SLOTS_PER_KES_PERIOD, START, MAX_KES_EVOLUTIONS).expect("periods")
    }

    /// The first slot of the period `offset` periods after the certificate's start.
    fn first_slot(offset: u64) -> u64 {
        (START + offset) * SLOTS_PER_KES_PERIOD
    }

    #[test]
    fn the_periods_are_those_of_cardano_nodes_forge_state_info() {
        let kes = periods_at(first_slot(10) + 5);
        assert_eq!(
            kes,
            KesPeriods {
                current: START + 10,
                start: START,
                expiry: START + 62,
                remaining: 52,
            }
        );
        assert!(kes.usable());
        // The last slot the key signs, and the first it does not.
        let last = periods_at(first_slot(62) - 1);
        assert_eq!((last.current, last.remaining), (START + 61, 1));
        assert!(last.usable());
        let over = periods_at(first_slot(62));
        assert_eq!((over.current, over.remaining), (START + 62, 0));
        assert!(!over.usable());
        // Long after: nothing wraps.
        assert_eq!(periods_at(first_slot(1000)).remaining, 0);
        // Before the certificate starts nothing is left to sign with either.
        let early = periods_at(first_slot(0) - 1);
        assert_eq!((early.current, early.remaining), (START - 1, 0));
        assert!(!early.usable());
        // A network without KES periods has none to show.
        assert_eq!(KesPeriods::at(5, 0, START, MAX_KES_EVOLUTIONS), None);
    }

    #[test]
    fn the_notice_follows_the_periods_left() {
        let notice = |offset| KesNotice::of(&periods_at(first_slot(offset)));
        assert_eq!(notice(0), None);
        assert_eq!(notice(54), None, "8 left");
        assert_eq!(notice(55), Some(KesNotice::ExpiresSoon { remaining: 7 }));
        assert_eq!(notice(60), Some(KesNotice::ExpiresSoon { remaining: 2 }));
        assert_eq!(notice(61), Some(KesNotice::LastPeriod));
        assert_eq!(notice(62), Some(KesNotice::Expired));
        assert_eq!(
            KesNotice::of(&periods_at(first_slot(0) - 1)),
            Some(KesNotice::NotYetValid)
        );
        assert!(KesNotice::Expired.cannot_forge());
        assert!(KesNotice::NotYetValid.cannot_forge());
        assert!(!KesNotice::LastPeriod.cannot_forge());
        assert!(!KesNotice::ExpiresSoon { remaining: 2 }.cannot_forge());
    }

    /// Every slot of the key's last eight periods and of the one after, a second each as on
    /// mainnet: one warning per period, one line for the last period, and the error for the
    /// expired key at its bounded rate.
    #[tokio::test(start_paused = true)]
    async fn the_last_periods_are_each_warned_of_once_and_an_expired_key_at_a_bounded_rate() {
        // Every 60th slot keeps the test short; the clock still moves a second per slot.
        const STEP: u64 = 60;
        let mut watch = KesWatch::default();
        let mut written = Vec::new();
        for slot in (first_slot(54)..first_slot(63)).step_by(STEP as usize) {
            if let Some(notice) = watch.observe(&periods_at(slot), Instant::now()) {
                written.push((slot, notice));
            }
            tokio::time::advance(Duration::from_secs(STEP)).await;
        }

        let mut expected: Vec<(u64, KesNotice)> = (2..=7)
            .rev()
            .map(|remaining| {
                (
                    first_slot(62 - remaining),
                    KesNotice::ExpiresSoon { remaining },
                )
            })
            .collect();
        expected.push((first_slot(61), KesNotice::LastPeriod));
        let soon = expected.len();
        assert_eq!(written[..soon], expected[..], "one line per period");

        let expired = &written[soon..];
        let repeats = SLOTS_PER_KES_PERIOD / KES_ERROR_REPEAT.as_secs();
        assert_eq!(expired.len() as u64, repeats, "one error per interval");
        assert_eq!(expired[0], (first_slot(62), KesNotice::Expired));
        for pair in expired.windows(2) {
            assert_eq!(pair[1].1, KesNotice::Expired);
            assert_eq!(pair[1].0 - pair[0].0, KES_ERROR_REPEAT.as_secs());
        }
        assert_eq!(watch.last(), Some(KesNotice::Expired));
    }

    #[tokio::test(start_paused = true)]
    async fn a_certificate_that_is_not_valid_yet_is_an_error_until_it_starts() {
        let mut watch = KesWatch::default();
        let early = periods_at(first_slot(0) - 1);
        assert_eq!(
            watch.observe(&early, Instant::now()),
            Some(KesNotice::NotYetValid)
        );
        tokio::time::advance(KES_ERROR_REPEAT - Duration::from_secs(1)).await;
        assert_eq!(watch.observe(&early, Instant::now()), None);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            watch.observe(&early, Instant::now()),
            Some(KesNotice::NotYetValid)
        );
        // Its first period begins: nothing is wrong, and nothing is said.
        assert_eq!(
            watch.observe(&periods_at(first_slot(0)), Instant::now()),
            None
        );
        assert_eq!(watch.last(), None);
    }

    /// A new certificate (SIGHUP) in the same state as the old one is a new key.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_key_is_judged_anew() {
        let mut watch = KesWatch::default();
        let last = periods_at(first_slot(61));
        assert_eq!(
            watch.observe(&last, Instant::now()),
            Some(KesNotice::LastPeriod)
        );
        assert_eq!(watch.observe(&last, Instant::now()), None);
        watch.forget();
        assert_eq!(
            watch.observe(&last, Instant::now()),
            Some(KesNotice::LastPeriod)
        );
    }

    #[test]
    fn each_reason_for_not_leading() {
        assert_eq!(CannotLead::of(5, 100, true), None);
        // Stake of a pool that has retired since still leads.
        assert_eq!(CannotLead::of(5, 100, false), None);
        assert_eq!(CannotLead::of(0, 100, true), Some(CannotLead::NoStake));
        assert_eq!(
            CannotLead::of(0, 100, false),
            Some(CannotLead::NotRegistered)
        );
        assert_eq!(
            CannotLead::of(0, 0, true),
            Some(CannotLead::NoStakeDistribution)
        );
        assert_eq!(
            CannotLead::of(0, 0, false),
            Some(CannotLead::NoStakeDistribution)
        );
        let texts = [
            CannotLead::NoStakeDistribution.text(),
            CannotLead::NotRegistered.text(),
            CannotLead::NoStake.text(),
        ];
        assert!(texts[0] != texts[1] && texts[1] != texts[2] && texts[0] != texts[2]);
    }

    #[test]
    fn a_reason_is_given_once_and_again_when_it_changes() {
        let mut watch = LeadWatch::default();
        // A pool that leads from the start has nothing said of it.
        assert_eq!(watch.observe(None), None);
        let cannot = |reason| Some(LeadChange::Cannot(reason));
        assert_eq!(
            watch.observe(Some(CannotLead::NotRegistered)),
            cannot(CannotLead::NotRegistered)
        );
        for _ in 0..1000 {
            assert_eq!(watch.observe(Some(CannotLead::NotRegistered)), None);
        }
        assert_eq!(
            watch.observe(Some(CannotLead::NoStake)),
            cannot(CannotLead::NoStake)
        );
        assert_eq!(watch.last(), Some(CannotLead::NoStake));
        assert_eq!(watch.observe(None), Some(LeadChange::CanAgain));
        assert_eq!(watch.observe(None), None);
        assert_eq!(
            watch.observe(Some(CannotLead::NoStake)),
            cannot(CannotLead::NoStake)
        );
    }
}
