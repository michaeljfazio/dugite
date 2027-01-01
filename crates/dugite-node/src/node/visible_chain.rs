//! The node's side of the visible chain (`ChainDB::show_chain_to`), which ends at the last block
//! that the ledger has validated.
//!
//! Peers and local clients see this chain and no other. The step that moves it also moves and
//! wakes their followers, so nothing else announces a block or a roll back.

use std::collections::HashSet;
use std::sync::Arc;

use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::SlotNo;
use dugite_storage::{ChainDB, Shown};
use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::{error, trace, warn};

use super::Node;

/// Where a step is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// The selection and the ledger are on one chain.
    Settled,
    /// After a rollback of the ledger, which may be on its way to another place.
    Rollback,
    /// The selection has moved, and the ledger is still on the chain that is left.
    BeforeSwitch,
    /// The maintenance tick. There is nothing left to show, or a call is missing.
    Tick,
}

/// The state in which the ledger is ahead of the store.
const NOT_STORED: &str = "the ledger's tip is not stored";

/// The last visible block, for those who go by what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OurTip {
    pub(super) point: Point,
    /// The endorser block that its header announces, and the hash of the header.
    pub(super) announces: Option<(LeiosPoint, Hash32)>,
}

impl Default for OurTip {
    fn default() -> Self {
        let (point, announces) = (Point::Origin, None);
        Self { point, announces }
    }
}

impl OurTip {
    pub(super) fn of(ledger: &LedgerState) -> Self {
        let point = ledger.tip.point.clone();
        let announced = ledger.last_eb_announcement.as_ref();
        let announced = announced.filter(|eb| point.slot() == Some(eb.slot));
        let announces = announced.map(|eb| {
            let (slot, hash) = (eb.slot, eb.announcement.hash);
            (LeiosPoint { slot, hash }, eb.header_hash)
        });
        Self { point, announces }
    }
}

/// The ledger at a tip of the visible chain: a copy, so that whoever forges or votes on it waits
/// for no block that is being applied, and no rollback takes it away.
///
/// Like every copy it holds on to the files that the UTxO store had then
/// ([`LedgerState::clone_for_mempool`]).
#[derive(Debug)]
pub(super) struct TipLedger {
    /// Boxed, or every future that waits for a tip to be shown has room for a whole ledger.
    pub(super) state: Box<LedgerState>,
    /// The predecessor of the tip. `None` if the tip is no block of the VolatileDB.
    pub(super) prev_hash: Option<Hash32>,
}

/// The ledgers at the last two tips. The one before is the state of the predecessor, unless a
/// fork switch lies between them: a block of ours that competes with the tip is made on it.
#[derive(Debug, Clone, Default)]
pub(super) struct TipLedgers {
    pub(super) newest: Option<Arc<TipLedger>>,
    pub(super) before: Option<Arc<TipLedger>>,
}

/// What was logged last, so that a state that lasts is logged once, and what others wait for.
#[derive(Debug, Default)]
pub(super) struct Watched {
    /// The tip of the visible chain, as of the last time the ledger was there.
    tip: watch::Sender<OurTip>,
    /// The ledger there, while somebody forges and the chain is not far behind the clock.
    ledgers: watch::Sender<TipLedgers>,
    last: Mutex<Option<&'static str>>,
    /// Ledger and visible chain, as a tick found them apart and asked for a selection.
    apart: Mutex<Option<(Point, Point)>>,
    /// Every error, for the tests.
    #[cfg(test)]
    faults: Mutex<Vec<String>>,
    /// The adoption of a block, the time to its announcement, and the step's part of that.
    #[cfg(test)]
    pub(super) times: Mutex<Vec<(std::time::Instant, std::time::Duration, std::time::Duration)>>,
}

impl Watched {
    /// The tip of the visible chain. A fork switch changes it once, when it has settled.
    pub(super) fn our_tip(&self) -> watch::Receiver<OurTip> {
        self.tip.subscribe()
    }

    pub(super) fn ledgers(&self) -> watch::Receiver<TipLedgers> {
        self.ledgers.subscribe()
    }

    /// Whether the copy at `tip` is still to be made.
    fn lacks_ledger(&self, tip: &Point) -> bool {
        let ledgers = self.ledgers.borrow();
        ledgers.newest.as_ref().map(|at| &at.state.tip.point) != Some(tip)
    }

    /// `state` is the ledger at the tip of the visible chain of `db`, which stays locked
    /// meanwhile, so that the two are never seen apart. Returns the copy that is not needed any
    /// more, for the caller to drop without that lock.
    pub(super) fn publish(&self, db: &ChainDB, state: Box<LedgerState>) -> Option<Arc<TipLedger>> {
        let hash = state.tip.point.hash();
        let link = hash.and_then(|hash| db.get_volatile_block_link(hash));
        let prev_hash = link.map(|(_, _, prev_hash)| prev_hash);
        let new = Arc::new(TipLedger { state, prev_hash });
        let mut dropped = None;
        self.ledgers.send_modify(|ledgers| {
            let same = |old: &Arc<TipLedger>| old.state.tip.point == new.state.tip.point;
            let old = ledgers.newest.replace(Arc::clone(&new));
            dropped = match old {
                Some(old) if !same(&old) => ledgers.before.replace(old),
                old => old,
            };
        });
        dropped
    }

    /// Nobody needs the copies now.
    fn drop_ledgers(&self) {
        if self.ledgers.borrow().newest.is_some() {
            drop(self.ledgers.send_replace(TipLedgers::default()));
        }
    }

    pub(super) fn show_tip(&self, new: OurTip) {
        self.tip.send_if_modified(|tip| {
            let moved = *tip != new;
            *tip = new;
            moved
        });
    }

    /// Whether `state` is new. `None` is the state in which all is well.
    fn is_new(&self, state: Option<&'static str>) -> bool {
        std::mem::replace(&mut *self.last.lock(), state) != state
    }

    fn fault(&self, what: &'static str, ledger: &Point, visible: &Point, selected: &Point) {
        #[cfg(test)]
        self.faults.lock().push(format!(
            "{what}: ledger {ledger}, visible {visible}, selected {selected}"
        ));
        if self.is_new(Some(what)) {
            error!(%ledger, %visible, %selected, "Visible chain: {what}");
        }
    }

    /// The errors so far. A test that expects some takes them; any other fails with them.
    #[cfg(test)]
    pub(super) fn take_faults(&self) -> Vec<String> {
        std::mem::take(&mut self.faults.lock())
    }

    /// For a test that leaves the ledger ahead of the store.
    #[cfg(test)]
    #[track_caller]
    pub(super) fn assert_not_stored(&self) {
        assert_eq!(self.last.lock().take(), Some(NOT_STORED));
    }

    /// The one error that a test makes on purpose.
    #[cfg(test)]
    #[track_caller]
    pub(super) fn assert_one_fault(&self, what: &str) {
        let faults = self.take_faults();
        assert!(faults.len() == 1 && faults[0].contains(what), "{faults:#?}");
    }
}

#[cfg(test)]
impl Drop for Watched {
    fn drop(&mut self) {
        let faults = self.take_faults();
        if !std::thread::panicking() {
            assert!(faults.is_empty(), "the visible chain: {faults:#?}");
            let last = self.last.get_mut();
            assert_ne!(*last, Some(NOT_STORED), "the visible chain");
        }
    }
}

impl Node {
    /// Whether the ledger at `tip` is to be copied for the forger and the voter: only if we
    /// forge, and only while a slot of now can be forecast from it.
    async fn needs_tip_ledger(&self) -> impl Fn(&Point) -> bool {
        let now = match self.forging.is_enabled() {
            true => self.current_wall_clock_slot().await,
            false => None,
        };
        let window = dugite_consensus::stability_window_slots(
            self.consensus.security_param,
            self.consensus.active_slot_coeff_rational,
        );
        move |tip| {
            let behind = |now: SlotNo| {
                let tip = tip.slot().map(|slot| slot.0);
                super::should_skip_forge_for_catch_up(tip, now.0, window)
            };
            now.is_some_and(|now| !behind(now))
        }
    }

    /// Let the visible chain follow the ledger, whose tip is validated. Called wherever the
    /// ledger has got to a new tip and the selection has settled on it, before anyone is told.
    ///
    /// Not to be called with the ledger or the ChainDB locked. It holds one lock at a time.
    pub(super) async fn show_applied_chain(&self, step: Step) {
        // The ledger may be at no chain's tip, and the node is stopping.
        if self.ledger_halted().is_some() {
            return;
        }
        // The Plutus scripts of the blocks from here on are still to be run.
        let unconfirmed = self.pending_phase2_anchor.as_ref();
        let is_needed = self.needs_tip_ledger().await;
        let (ledger, tip, copy) = match unconfirmed.filter(|_| !self.pending_phase2.is_empty()) {
            Some(anchor) => (anchor.clone(), None, None),
            None => {
                let ledger = self.ledger_state.read().await;
                let tip = OurTip::of(&ledger);
                let is_needed = is_needed(&tip.point);
                if !is_needed {
                    self.visible_chain.drop_ledgers();
                }
                let copy = is_needed && self.visible_chain.lacks_ledger(&tip.point);
                let copy = copy.then(|| Box::new(ledger.clone_for_mempool()));
                (tip.point.clone(), Some(tip), copy)
            }
        };
        // The usual tick, four times a second, waits for no reader.
        if step == Step::Tick {
            let db = self.chain_db.read().await;
            if db.visible_tip() == ledger && db.get_tip().point == ledger {
                let old = copy.and_then(|copy| self.visible_chain.publish(&db, copy));
                drop(db);
                drop(old);
                self.visible_chain.is_new(None);
                self.visible_chain.apart.lock().take();
                return;
            }
        }
        let (shown, visible, selected, old) = {
            let mut db = self.chain_db.write().await;
            let shown = db.show_chain_to(&ledger);
            let visible = db.visible_tip();
            let copy = copy.filter(|_| visible == ledger);
            let old = copy.and_then(|copy| self.visible_chain.publish(&db, copy));
            (shown, visible, db.get_tip().point, old)
        };
        drop(old);
        if let Some(tip) = tip.filter(|tip| tip.point == visible) {
            self.visible_chain.show_tip(tip);
        }
        // The ledger may be on a worse chain than the visible one, which stays, until the
        // stored blocks have been looked at again.
        let settled = self.unsettled_selections == 0 && !self.reselect.is_pending();
        trace!(?step, ?shown, %ledger, %visible, %selected, "Visible chain: step");
        let fault = match (shown, step) {
            (Shown::Moved, Step::Tick) => "the ledger moved and its chain was not shown",
            (Shown::NotBetter, Step::Settled | Step::Tick) if settled => {
                "the chain that was settled on is not better than the visible one"
            }
            (Shown::DoesNotConnect, _) => "the ledger's chain does not connect to it",
            // The ledger ahead of the store, until the blocks have arrived.
            (Shown::NotStored, _) => {
                if self.visible_chain.is_new(Some(NOT_STORED)) {
                    warn!(%ledger, %visible, "Visible chain: the ledger's tip is not stored");
                }
                return;
            }
            (Shown::Moved | Shown::NothingToDo, Step::Settled)
                if visible != selected && self.pending_phase2.is_empty() =>
            {
                "it ends at the ledger's tip, but the selected chain does not"
            }
            _ => {
                self.visible_chain.is_new(None);
                return;
            }
        };
        self.visible_chain
            .fault(fault, &ledger, &visible, &selected);
    }

    /// Once a selection has settled, the ledger, the selected and the visible chain end at one
    /// block. If they do not, nothing but a new block could change that, and a node that makes
    /// the only blocks would stand still. So the stored blocks are looked at once more, from
    /// the ledger's place: chain selection goes back to the visible chain if none is better.
    /// If that does not help, the node stops: a start makes the visible chain anew.
    ///
    /// Two states are left to others. A ledger ahead of the store waits for blocks (the apply
    /// watchdog), and so does one that is visible but behind the selection (the ledger
    /// watchdog).
    async fn bring_the_chains_together(&self) {
        let settled = self.unsettled_selections == 0 && !self.reselect.is_pending();
        if !settled || !self.pending_phase2.is_empty() {
            return;
        }
        let ledger = self.ledger_state.read().await.tip.point.clone();
        let (visible, selected, can_cut) = {
            let db = self.chain_db.read().await;
            if ledger.hash().is_some_and(|hash| !db.has_block(hash)) {
                return;
            }
            let can_cut = super::can_cut_selection_to(&db, &ledger);
            (db.visible_tip(), db.get_tip().point, can_cut)
        };
        let together = visible == ledger && (selected == ledger || selected.slot() > ledger.slot());
        let apart = (!together).then(|| (ledger.clone(), visible.clone()));
        let before = std::mem::replace(&mut *self.visible_chain.apart.lock(), apart.clone());
        if together {
            return;
        }
        if before == apart {
            self.halt_for_a_restart(
                &format!(
                    "The ledger ends at {ledger}, the selected chain at {selected} and the chain \
                     that peers see at {visible}, and another chain selection did not bring them \
                     together."
                ),
                "Restart the node: it goes on from the newest ledger snapshot on the selected \
                 chain. If it halts for this reason again, import the database again with \
                 `dugite-node mithril-import`.",
            );
            return;
        }
        warn!(
            %ledger, %visible, %selected,
            "Visible chain: it is not where the ledger is. The stored blocks are looked at again"
        );
        if can_cut && selected != ledger {
            self.cut_selected_chain(&ledger).await;
        }
        self.reselect.request();
    }

    /// What the maintenance tick does: take a step that was forgotten, and look for refused
    /// blocks on the visible chain. Either is a defect of the node.
    pub(super) async fn check_visible_chain(&self) {
        if self.ledger_halted().is_some() {
            return;
        }
        self.show_applied_chain(Step::Tick).await;
        self.bring_the_chains_together().await;
        // Copied, so that the ChainDB is never locked under the lock of the set.
        let invalid: HashSet<Hash32> = match &self.chain_sel_handle {
            Some(handle) => handle.invalid_cache.read().await.hash_set(),
            None => return,
        };
        if invalid.is_empty()
            || self
                .chain_db
                .read()
                .await
                .first_visible_of(&invalid)
                .is_none()
        {
            return;
        }
        let mut db = self.chain_db.write().await;
        let Some(refused) = db.first_visible_of(&invalid) else {
            return;
        };
        let visible = db.visible_tip();
        db.hide_blocks(&[refused]);
        drop(db);
        error!(%refused, %visible, "Visible chain: a refused block was on it");
        #[cfg(test)]
        self.visible_chain
            .faults
            .lock()
            .push(format!("refused block {refused} was visible"));
    }
}
