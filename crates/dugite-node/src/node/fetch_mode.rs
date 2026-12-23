//! The fetch mode, by which the governor chooses how often it churns and which hot peer
//! it gives up first.
//!
//! ouroboros-consensus-diffusion 5.5.0.0 `MiniProtocol/BlockFetch/ClientInterface.hs`
//! L85-129 (`readFetchModeDefault`) and cardano-diffusion 1.4.1.0 `FetchMode.hs`
//! (`mkReadFetchMode`).

use super::{Node, WallClockSlot};
use crate::gsm::GsmSnapshot;

/// `maxSlotsBehind`.
const MAX_SLOTS_BEHIND: u64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchMode {
    /// `GenesisFetchMode`.
    Genesis,
    /// `PraosFetchMode FetchModeBulkSync`.
    BulkSync,
    /// `PraosFetchMode FetchModeDeadline`.
    Deadline,
}

impl FetchMode {
    /// `tip`: the slot of our chain's tip, `None` at Origin.
    pub(crate) fn read(
        gsm: GsmSnapshot,
        bootstrap_peers_required: bool,
        now: WallClockSlot,
        tip: Option<u64>,
    ) -> Self {
        if gsm.genesis_mode {
            return if gsm.ledger_too_old() {
                Self::Genesis
            } else {
                Self::Deadline
            };
        }
        if bootstrap_peers_required {
            return Self::BulkSync;
        }
        let now = match now {
            WallClockSlot::At(slot) => slot,
            // `CurrentSlotUnknown`.
            WallClockSlot::PastHorizon => return Self::BulkSync,
            // cardano-node always has one. As for the at-tip switch, there is nothing
            // to judge the tip by.
            WallClockSlot::NoSystemStart => return Self::Deadline,
        };
        // A tip past the clock's slot wraps to a great distance there too.
        let behind = tip.map_or(now.saturating_add(1), |tip| now.wrapping_sub(tip));
        if behind < MAX_SLOTS_BEHIND {
            Self::Deadline
        } else {
            Self::BulkSync
        }
    }

    /// Whether this is anything but the deadline mode.
    pub(crate) fn is_bulk(self) -> bool {
        self != Self::Deadline
    }
}

impl Node {
    pub(crate) async fn fetch_mode(&self) -> FetchMode {
        let gsm = *self.gsm_snapshot_rx.borrow();
        FetchMode::read(
            gsm,
            self.bootstrap_peers_required(gsm.state),
            self.wall_clock_slot_for_tip_judgement().await,
            self.ledger_tip_slot().map(|slot| slot.0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gsm::GenesisSyncState::{self, CaughtUp, PreSyncing, Syncing};
    use WallClockSlot::{At, NoSystemStart, PastHorizon};

    fn read(
        genesis: bool,
        state: GenesisSyncState,
        required: bool,
        now: WallClockSlot,
        tip: Option<u64>,
    ) -> FetchMode {
        let gsm = GsmSnapshot::starting_in(state, genesis, genesis);
        FetchMode::read(gsm, required, now, tip)
    }

    /// In Praos mode without bootstrap peers only the distance to the wall clock counts,
    /// whatever the state: such a node is in PreSyncing at the tip too.
    #[test]
    fn a_praos_node_without_bootstrap_peers_goes_by_the_distance_to_now() {
        for state in [PreSyncing, Syncing, CaughtUp] {
            for (now, tip, mode) in [
                (At(5000), Some(5000), FetchMode::Deadline),
                (At(5000), Some(4001), FetchMode::Deadline),
                (At(5000), Some(4000), FetchMode::BulkSync),
                (At(5000), Some(5001), FetchMode::BulkSync),
                (At(998), None, FetchMode::Deadline),
                (At(999), None, FetchMode::BulkSync),
                (PastHorizon, Some(5000), FetchMode::BulkSync),
                (NoSystemStart, Some(0), FetchMode::Deadline),
            ] {
                assert_eq!(
                    read(false, state, false, now, tip),
                    mode,
                    "{state} {now:?} {tip:?}"
                );
            }
        }
    }

    /// While bootstrap peers are required the mode is bulk sync, at the tip too.
    #[test]
    fn bootstrap_peers_required_is_bulk_sync() {
        for state in [PreSyncing, Syncing] {
            assert_eq!(
                read(false, state, true, At(5000), Some(5000)),
                FetchMode::BulkSync
            );
        }
    }

    /// In Genesis mode only the state counts.
    #[test]
    fn a_genesis_node_goes_by_its_state() {
        for (now, tip) in [(At(5000), Some(5000)), (PastHorizon, None)] {
            for (state, mode) in [
                (PreSyncing, FetchMode::Genesis),
                (Syncing, FetchMode::Genesis),
                (CaughtUp, FetchMode::Deadline),
            ] {
                assert_eq!(read(true, state, false, now, tip), mode, "{state} {now:?}");
                assert_eq!(mode.is_bulk(), state != CaughtUp);
            }
        }
    }

    /// The node reads its own tip and clock: a Praos node with an old tip syncs in bulk,
    /// and one at the tip does not, though its state is PreSyncing both times.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_node_reads_its_own_tip_and_clock() {
        use crate::node::era_tag_tests::Harness;
        let mut h = Harness::new(10).await;
        let (tip, _) = h.bootstrap(dugite_primitives::era::Era::Conway, 10).await;
        assert_eq!(h.node.gsm_snapshot_rx.borrow().state, PreSyncing);
        for (now, mode) in [
            (tip, FetchMode::Deadline),
            (tip + 999, FetchMode::Deadline),
            (tip + 1000, FetchMode::BulkSync),
        ] {
            h.node.wall_clock_slot_for_test = Some(now);
            assert_eq!(h.node.fetch_mode().await, mode, "{now}");
        }
    }
}
