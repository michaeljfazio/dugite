//! Which refusals every start would repeat, and the removal of such blocks.
//!
//! cardano-node keeps an invalid block in its VolatileDB: its next start validates
//! the chain again, from a ledger at or below the ImmutableDB tip, and goes on to the
//! next candidate (`initialChainSelection` and `chainSelection`,
//! ouroboros-consensus 5.5.0.0 `ChainDB/Impl/ChainSel.hs`). dugite may start above the
//! point where the next candidate branches off, and then has to stop. A block that
//! stayed stored would be selected and refused again at every start.

use dugite_consensus::ConsensusError;
use dugite_ledger::state::LedgerError;
use dugite_primitives::block::Block;
use dugite_primitives::hash::Hash32;
use tracing::{error, warn};

use super::Node;

/// Whether this binary refuses the block again whenever it applies it to its
/// parent. No `_` arm: a new error has to be placed.
pub(super) fn by_the_ledger(error: &LedgerError) -> bool {
    match error {
        LedgerError::UnexpectedBlockNo { .. }
        | LedgerError::InvalidTransaction(_)
        | LedgerError::ValidationTagMismatch { .. }
        | LedgerError::BlockTxValidationFailed { .. }
        | LedgerError::WrongBlockBodySize { .. }
        | LedgerError::Phase2CollectErrors { .. }
        | LedgerError::ByronSignatureInvalid { .. }
        | LedgerError::ByronBodyProofMismatch { .. }
        | LedgerError::ByronRuleViolation { .. }
        | LedgerError::ByronPbftInvalidSlot { .. }
        | LedgerError::ByronPbftExceededSignThreshold { .. } => true,
        // No refusal: the node stops ([`Node::halt_at_an_unjudged_block`]), and the block stays.
        LedgerError::EndorserBlockDoesNotApply { .. } => false,
        // No refusal either: the chain waits at the parent ([`endorser_block_is_missing`]).
        LedgerError::EndorserBlockMissing { .. } => false,
        // The ledger was on another block, the stored copy is not the block its hash
        // names, or this node's own state is at fault.
        LedgerError::BlockDoesNotConnect { .. }
        | LedgerError::WrongBlockEra { .. }
        | LedgerError::BlockBodyUnmeasurable
        | LedgerError::UtxoError(_)
        | LedgerError::EpochTransition(_)
        | LedgerError::UtxoStoreRestore(_)
        | LedgerError::UnreadableSnapshot(_)
        | LedgerError::DamagedSnapshot { .. }
        | LedgerError::OtherStakeThanOutputs(_)
        | LedgerError::InvalidProtocolParam(_) => false,
    }
}

/// Whether the ledger stopped at a block that this node can neither apply nor refuse, see
/// [`Node::halt_at_an_unjudged_block`].
pub(super) fn is_at_an_unjudged_block(error: &LedgerError) -> bool {
    matches!(error, LedgerError::EndorserBlockDoesNotApply { .. })
}

/// What to do about a block that this node can neither apply nor refuse. On the ImmutableDB's
/// chain, which has no other candidate, the node has to stop at it.
pub(super) fn remedy_for(error: &LedgerError) -> Option<&'static str> {
    match error {
        LedgerError::EndorserBlockDoesNotApply { .. } => Some(CERTIFIED_BUT_NOT_APPLICABLE),
        LedgerError::EndorserBlockMissing { .. } => Some(FINAL_WITHOUT_ITS_ENDORSER_BLOCK),
        _ => None,
    }
}

/// The store makes the endorser block final before the block, so somebody has deleted it, or the
/// ImmutableDB is from elsewhere. A start cuts the ImmutableDB before the first such block that it
/// checks (`certifiesPromotedEb`), and after a clean stop that is the last chunk alone. This stop
/// is not a clean one ([`Node::recover_if_missing`]), so the next start checks all of them.
pub(super) const FINAL_WITHOUT_ITS_ENDORSER_BLOCK: &str =
    "The ImmutableDB has the block, but the `leios` folder of the database does not have the \
     endorser block. A Mithril snapshot does not contain endorser blocks. Restart the node: that \
     start checks all stored blocks, removes the first one whose endorser block is not there and \
     those after it, and the node fetches them again with their endorser blocks. It cannot use a \
     ledger snapshot from after that block, so it may replay the ledger from genesis. If somebody \
     has deleted the `leios` folder, restore it before the restart instead.";

/// Say it if the chain ends before `block` because its certificate is valid and the node does not
/// have the endorser block. Returns whether that is so.
///
/// Chain selection passes over such a block, so the endorser block was there when the block was
/// selected. Nobody is to blame.
pub(super) fn endorser_block_is_missing(error: &LedgerError, block: &Block) -> bool {
    if !matches!(error, LedgerError::EndorserBlockMissing { .. }) {
        return false;
    }
    warn!(
        block = block.block_number().0,
        hash = %block.hash().to_hex(),
        "{error}. The block is not invalid. The node stays on the chain without it for now"
    );
    true
}

/// cardano-node dies at such a block too, at every start (`InvalidEndorserBlockReferences`).
const CERTIFIED_BUT_NOT_APPLICABLE: &str =
    "A quorum of the stake certified this endorser block, so the ledger state or the version of \
     this node is likely wrong. A restart does not help: every start stops at this block. \
     Report it with this message, and start from another ledger snapshot or an upgraded node.";

/// [`by_the_ledger`] for the header rules.
pub(super) fn by_the_header_rules(error: &ConsensusError) -> bool {
    match error {
        ConsensusError::InvalidBlock(_)
        | ConsensusError::UnexpectedBlockNo { .. }
        | ConsensusError::NotSlotLeader
        | ConsensusError::InvalidVrfProof
        | ConsensusError::InvalidKesSignature
        | ConsensusError::InvalidOperationalCert
        | ConsensusError::KesExpired { .. }
        | ConsensusError::KesPeriodBeforeCert { .. }
        | ConsensusError::EmptyVrfKey
        | ConsensusError::EmptyIssuerVkey
        | ConsensusError::CheckpointMismatch { .. }
        | ConsensusError::VrfVerification(_)
        | ConsensusError::OpcertSequenceRegression { .. }
        | ConsensusError::VrfKeyMismatch
        | ConsensusError::UnknownBlockIssuer(_)
        | ConsensusError::OpcertCounterOverIncremented { .. }
        | ConsensusError::UnregisteredPool { .. }
        | ConsensusError::BlockBodyTooLarge { .. }
        | ConsensusError::BlockHeaderTooLarge { .. }
        | ConsensusError::NotActiveOverlaySlot { .. }
        | ConsensusError::WrongGenesisDelegate { .. }
        | ConsensusError::UnknownGenesisKey(_)
        | ConsensusError::GenesisVrfKeyMismatch { .. }
        | ConsensusError::LeiosEbTooBig { .. }
        | ConsensusError::LeiosCertWithoutAnnouncement { .. }
        | ConsensusError::LeiosCertTooYoung { .. }
        | ConsensusError::MalformedHeaderField { .. } => true,
        // Only an upgrade of the node changes this one, and peers have the block.
        ConsensusError::ObsoleteNode { .. } => true,
        // Like `BlockBodyUnmeasurable`: dugite could not read the bytes.
        ConsensusError::HeaderUnmeasurable(_) => false,
        // The node's configuration is at fault.
        ConsensusError::LeiosParametersUnknown => false,
        // The clock, the parent, the reach of the ledger view, or the stored copy. The
        // check of a stored block at the start returns none of the first three
        // (`validate_stored_header_full` looks at neither the clock nor the forecast).
        ConsensusError::FutureBlock { .. }
        | ConsensusError::DoesNotExtendChain
        | ConsensusError::OutsideForecast(_)
        | ConsensusError::WrongEra(_)
        | ConsensusError::BodyHashMismatch { .. }
        | ConsensusError::BodyExtractionFailed
        | ConsensusError::LeiosCertFlagMismatch { .. }
        | ConsensusError::LeiosCertWithTransactions { .. } => false,
    }
}

/// The block may be valid: say what the operator has to do about it.
pub(super) fn say_if_the_node_is_too_old(error: &ConsensusError, block: &Block) {
    if let Some(message) = too_old(error) {
        error!(slot = block.slot().0, hash = %block.hash().to_hex(), "{message}");
    }
}

fn too_old(error: &ConsensusError) -> Option<String> {
    let ConsensusError::ObsoleteNode {
        chain_pv,
        node_max_pv,
    } = error
    else {
        return None;
    };
    Some(format!(
        "This node is too old for the block: the chain is at protocol version {chain_pv}, and \
         this version of the node supports up to {node_max_pv}. Upgrade the node. Until then it \
         refuses the block and disconnects from peers that build on it. The block may be \
         valid: it is removed from the store and fetched again after the upgrade."
    ))
}

/// Past this many, [`Refused`] forgets those that no start can meet.
const REFUSED_KEPT: usize = 1000;

/// The blocks refused since they were last removed, in that order.
pub(super) struct Refused {
    order: Vec<Hash32>,
    known: std::collections::HashSet<Hash32>,
    /// The length at which to look for some to forget.
    prune_at: usize,
}

impl Default for Refused {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            known: std::collections::HashSet::new(),
            prune_at: REFUSED_KEPT,
        }
    }
}

impl Refused {
    /// Returns true when it is time to [`Self::prune`].
    fn insert(&mut self, hash: Hash32) -> bool {
        if self.known.insert(hash) {
            self.order.push(hash);
        }
        self.order.len() > self.prune_at
    }

    /// Forget those for which `matters` is false. When most still matter, the next
    /// look comes at twice their number, so that not every insertion looks at all.
    fn prune(&mut self, matters: impl Fn(&Hash32) -> bool) {
        self.order.retain(|hash| matters(hash));
        self.known = self.order.iter().copied().collect();
        self.prune_at = REFUSED_KEPT.max(2 * self.order.len());
    }

    #[cfg(test)]
    pub(super) fn contains(&self, hash: &Hash32) -> bool {
        self.known.contains(hash)
    }
}

/// The refused blocks removed from the VolatileDB, for the message of a halt.
#[derive(Default)]
pub(super) struct Removed {
    /// Hash of the first one refused, and its slot if it was still stored.
    first: Option<(Option<u64>, Hash32)>,
    refused: usize,
    /// With the blocks after them.
    blocks: usize,
}

impl Removed {
    /// What the operator is told in place of "restart the node": the next start is not
    /// an ordinary one. `None` when nothing was removed.
    fn advice(&self, volatile: &std::path::Path) -> Option<String> {
        let (slot, hash) = self.first?;
        let slot = slot.map_or(String::new(), |slot| format!("at slot {slot}, "));
        Some(format!(
            "The cause may be stored blocks that this node refused: {} since it started, first the \
             one {slot}hash {hash} (the log above says why). They and the blocks after \
             them, {} in all, were removed from {}. The next start does not meet them again and selects \
             the best chain that is left. It resumes from a ledger snapshot on that chain, or \
             replays from genesis if there is none. That can take very long. Stopped with \
             SIGTERM, the replay saves a ledger snapshot and the next start goes on from there \
             (among the blocks of the VolatileDB, the newest, it saves none). Killed, it goes on \
             from the last one it saved: it saves one every 30 minutes, and before the first it \
             begins again. Re-importing via `dugite-node mithril-import` avoids that replay.",
            self.refused,
            self.blocks,
            volatile.display(),
            hash = hash.to_hex(),
        ))
    }
}

impl Node {
    /// Remember a stored block that the rules refuse, for [`Self::drop_refused_blocks`].
    /// The first one also gets the operator a word on what it can mean.
    /// Not to be called with the ChainDB locked.
    pub(super) async fn record_refused(&self, hash: Hash32) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            warn!(
                "This node refuses a stored block. If the rest of the network accepts it, this \
                 node is too old, its ledger state is wrong, or dugite has a bug: check the \
                 version, and report it with the log lines about the block"
            );
        });
        if self.refused_blocks.lock().insert(hash) {
            let db = self.chain_db.read().await;
            // Itself stored, or a block after it: either can bring it back.
            self.refused_blocks
                .lock()
                .prune(|hash| !db.volatile_with_descendants(&[*hash]).is_empty());
        }
    }

    /// Stop the node if the ledger cannot go on because a block certifies an endorser block that
    /// does not apply. Returns whether that is so. The block may be valid, and nothing is held
    /// against it or its sender: it stays stored, and every start stops at it until the node is upgraded.
    pub(super) fn halt_at_an_unjudged_block(&self, error: &LedgerError) -> bool {
        is_at_an_unjudged_block(error) && self.halt_without_a_verdict(error)
    }

    /// The same for a block of the ImmutableDB, with all that [`needs_an_upgrade`].
    pub(super) fn halt_without_a_verdict(&self, error: &LedgerError) -> bool {
        let Some(remedy) = remedy_for(error) else {
            return false;
        };
        self.halt_ledger(
            &format!(
                "The ledger cannot follow the selected chain. {error}, and without that block no \
                 later one can be applied."
            ),
            remedy,
        );
        self.recover_if_missing(error);
        true
    }

    /// `error` is of a block of the ImmutableDB. If its endorser block is missing, this run leaves
    /// no clean marker.
    pub(super) fn recover_if_missing(&self, error: &LedgerError) {
        let LedgerError::EndorserBlockMissing { endorser_block, .. } = error else {
            return;
        };
        if let Some(store) = &self.endorser_blocks {
            store.is_missing_for_a_final_block(*endorser_block);
        }
    }

    /// Halt because only a start can put the ledger on the selected chain. `remedy` is
    /// for a halt that no refused block caused.
    pub(super) fn halt_for_a_restart(&self, reason: &str, remedy: &str) {
        let advice = self
            .refused_removed
            .lock()
            .advice(&self.database_path.join("volatile"));
        self.halt_ledger(reason, advice.as_deref().unwrap_or(remedy));
    }

    /// Remove the refused blocks, and the stored blocks after them, for good. Called
    /// where the node may be about to stop, so that every start that stops has made
    /// the store smaller. Returns false, with the ledger halted, when they could not
    /// be removed: the next start would meet them again.
    pub(super) async fn drop_refused_blocks(&self) -> bool {
        let mut refused = std::mem::take(&mut *self.refused_blocks.lock()).order;
        if refused.is_empty() {
            return true;
        }
        let mut db = self.chain_db.write().await;
        let gone = db.volatile_with_descendants(&refused);
        if gone.is_empty() {
            return true;
        }
        // One that is gone already counts if blocks after it were still stored.
        refused.retain(|h| !db.volatile_with_descendants(&[*h]).is_empty());
        let first = refused.first().map(|h| {
            let meta = db.get_volatile_block_meta(h);
            (meta.map(|(slot, ..)| slot.0), *h)
        });
        if let Err(e) = db.remove_volatile_blocks_durable(&gone) {
            // A failed write is the reason of the stop; what follows only logs.
            self.halt_if_storage_stopped(&db);
            drop(db);
            self.halt_ledger(
                &format!(
                    "This node cannot apply a stored block (the log above says why), and that \
                     block and those after it ({} in all) could not be removed from the log in {}: {e}. Every start \
                     would meet them again.",
                    gone.len(),
                    self.database_path.join("volatile").display()
                ),
                "Remove the cause (a full disk, missing permissions, a failing disk) and \
                 start the node again.",
            );
            return false;
        }
        {
            let mut removed = self.refused_removed.lock();
            removed.first = removed.first.or(first);
            removed.refused += refused.len();
            removed.blocks += gone.len();
        }
        warn!(
            refused = refused.len(),
            blocks = gone.len(),
            "Removed the stored blocks this node cannot apply, and those after them"
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use dugite_ledger::state::LedgerError;
    use dugite_primitives::block::Point;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SlotNo;

    use crate::node::era_tag_tests::{build_node, Harness};
    use crate::node::startup_replay_tests::copy_crash_image;

    /// A node that is too old asks for an upgrade and does not call the block invalid.
    /// The message says what it does with the block until then.
    #[test]
    fn an_obsolete_node_asks_for_an_upgrade() {
        let error = dugite_consensus::ConsensusError::ObsoleteNode {
            chain_pv: 12,
            node_max_pv: 11,
        };
        assert!(super::by_the_header_rules(&error), "removed");
        let message = super::too_old(&error).expect("a message");
        for part in [
            "version 12",
            "up to 11",
            "Upgrade the node",
            "disconnects from peers",
            "may be valid",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(super::too_old(&dugite_consensus::ConsensusError::NotSlotLeader).is_none());
    }

    /// The halt names what was removed and what the next start is like, and only when
    /// something was removed.
    #[test]
    fn the_halt_says_what_was_removed_and_what_the_next_start_does() {
        let volatile = std::path::Path::new("/data/db/volatile");
        let hash = Hash32::from_bytes([7; 32]);
        let removed = super::Removed {
            first: Some((Some(41), hash)),
            refused: 2,
            blocks: 5,
        };
        let advice = removed.advice(volatile).expect("advice");
        for part in [
            "may be",
            "refused: 2 since",
            "slot 41",
            &hash.to_hex(),
            "5 in all",
            "/data/db/volatile",
            "from genesis",
            "very long",
            "SIGTERM",
            "Killed",
            "every 30 minutes",
        ] {
            assert!(advice.contains(part), "{part}: {advice}");
        }
        assert!(super::Removed::default().advice(volatile).is_none());
    }

    /// Refuse block 2 with `error`, with a block 3 stored on it, and say which of
    /// the two a node opened on the same files has.
    async fn stored_after(error: LedgerError) -> [bool; 2] {
        let mut h = Harness::new(10).await;
        let one = h.bootstrap(Era::Conway, 10).await;
        let mut prev = one;
        let mut blocks = Vec::new();
        for block_no in 2..=3 {
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, 10, prev.0 + 1, prev.0 + 200, block_no, prev.1)
                .await;
            let block = h.deliver(&cbor).await;
            prev = (slot, *block.hash());
            blocks.push((block, cbor));
        }
        let parent = Point::Specific(SlotNo(one.0), one.1);
        h.node
            .reject_stored_block(&blocks[0].0, &blocks[0].1, &error, &parent, "test")
            .await;
        assert!(h.node.drop_refused_blocks().await);
        let image = tempfile::tempdir().expect("tempdir");
        copy_crash_image(h.dir.path(), image.path());
        let node = build_node(image.path(), dugite_storage::StorageConfig::default());
        let db = node.chain_db.read().await;
        assert!(db.has_block(&one.1), "the parent stays");
        [0, 1].map(|i| db.has_block(blocks[i].0.hash()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_block_the_rules_refuse_is_removed_with_its_successors() {
        let refused = LedgerError::BlockTxValidationFailed {
            slot: 1,
            tx_hash: String::new(),
            errors: String::new(),
        };
        assert_eq!(stored_after(refused).await, [false, false]);
    }

    /// Nothing that is not the block's own fault removes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_of_the_node_removes_nothing() {
        for error in [
            LedgerError::UtxoError("Too many open files".into()),
            LedgerError::EpochTransition("no state".into()),
            LedgerError::BlockDoesNotConnect {
                expected: String::new(),
                got: String::new(),
            },
        ] {
            let what = error.to_string();
            assert_eq!(stored_after(error).await, [true, true], "{what}");
        }
    }

    /// The list of refused blocks does not grow with every block a peer sends, and
    /// forgets none that is stored, or that a stored block follows.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_refused_blocks_are_bounded_and_none_that_is_stored_is_forgotten() {
        let mut h = Harness::new(10).await;
        let one = h.bootstrap(Era::Conway, 10).await;
        let mut prev = one;
        let mut hashes = Vec::new();
        for block_no in 2..=4 {
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, 10, prev.0 + 1, prev.0 + 200, block_no, prev.1)
                .await;
            prev = (slot, *h.deliver(&cbor).await.hash());
            hashes.push(prev.1);
        }
        {
            // The first is gone, with the two after it stored.
            let mut db = h.node.chain_db.write().await;
            db.rollback_to_point(&Point::Specific(SlotNo(one.0), one.1))
                .expect("rollback");
            db.remove_volatile_block(&hashes[0]);
            assert!(
                !db.has_block(&hashes[0]) && db.has_block(&hashes[2]),
                "control"
            );
        }
        let kept = [hashes[0], hashes[2]];
        h.node.record_refused(kept[0]).await;
        h.node.record_refused(kept[1]).await;
        for i in 0..3 * super::REFUSED_KEPT as u64 {
            let mut unknown = [0xEE; 32];
            unknown[..8].copy_from_slice(&i.to_be_bytes());
            h.node.record_refused(Hash32::from_bytes(unknown)).await;
            let refused = h.node.refused_blocks.lock();
            assert!(refused.order.len() <= super::REFUSED_KEPT, "at {i}");
            assert_eq!(refused.order.len(), refused.known.len());
            assert!(kept.iter().all(|hash| refused.contains(hash)), "at {i}");
        }
    }

    /// When all of them still matter, none is forgotten, and the next look is far off.
    #[test]
    fn refused_blocks_that_all_matter_are_all_kept() {
        let mut refused = super::Refused::default();
        let mut looks = 0;
        let count = 10 * super::REFUSED_KEPT;
        for i in 0..count as u64 {
            let mut hash = [0; 32];
            hash[..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash);
            refused.insert(hash);
            if refused.insert(hash) {
                looks += 1;
                refused.prune(|_| true);
            }
        }
        assert_eq!(refused.order.len(), count, "each once");
        assert!((1..=5).contains(&looks), "{looks}");
    }

    /// The refused block is gone already, the one after it is not: that is removed, and
    /// a halt still names the refused one.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocks_after_a_refused_one_that_is_gone_are_removed_and_named() {
        let mut h = Harness::new(10).await;
        let one = h.bootstrap(Era::Conway, 10).await;
        let mut prev = one;
        let mut hashes = Vec::new();
        for block_no in 2..=3 {
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, 10, prev.0 + 1, prev.0 + 200, block_no, prev.1)
                .await;
            prev = (slot, *h.deliver(&cbor).await.hash());
            hashes.push(prev.1);
        }
        h.node.record_refused(hashes[0]).await;
        {
            let mut db = h.node.chain_db.write().await;
            db.rollback_to_point(&Point::Specific(SlotNo(one.0), one.1))
                .expect("rollback");
            db.remove_volatile_block(&hashes[0]);
            assert!(
                !db.has_block(&hashes[0]) && db.has_block(&hashes[1]),
                "control"
            );
        }
        assert!(h.node.drop_refused_blocks().await);
        assert!(!h.node.chain_db.read().await.has_block(&hashes[1]));
        let advice = h.node.refused_removed.lock().advice(h.dir.path());
        let advice = advice.expect("something was removed");
        assert!(advice.contains("refused: 1 since it started"), "{advice}");
        assert!(advice.contains(&hashes[0].to_hex()), "{advice}");
    }

    /// A rollback below the window halts the node. With `refuse` the ledger has refused
    /// the last block before. Returns why it halted, and whether that block is stored.
    async fn halt_below_the_window(
        storage: dugite_storage::StorageConfig,
        refuse: bool,
    ) -> (String, bool) {
        let mut h = Harness::new_with(10, 40, storage).await;
        let one = h.bootstrap(Era::Conway, 10).await;
        let mut prev = one;
        let mut last = None;
        for block_no in 2..=3 {
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, 10, prev.0 + 1, prev.0 + 200, block_no, prev.1)
                .await;
            let parent = Point::Specific(SlotNo(prev.0), prev.1);
            let block = h.deliver(&cbor).await;
            prev = (slot, *block.hash());
            last = Some((block, cbor, parent));
        }
        let (block, cbor, parent) = last.expect("block 3");
        if refuse {
            let error = LedgerError::BlockTxValidationFailed {
                slot: prev.0,
                tx_hash: String::new(),
                errors: String::new(),
            };
            // Refused twice, removed and counted once.
            for _ in 0..2 {
                h.node
                    .reject_stored_block(&block, &cbor, &error, &parent, "test")
                    .await;
            }
            assert_eq!(h.ledger_tip_point().await, parent, "control");
        }
        assert!(h.node.ledger_halted().is_none(), "control");
        h.node.reanchor_ledger_seq("test").await;
        let below = Point::Specific(SlotNo(one.0), one.1);
        assert!(!h.node.handle_ledger_rollback(&below).await, "control");
        let why = h.node.ledger_halted().expect("halted");
        assert!(why.contains("below the in-memory rollback window"), "{why}");
        let stored = h.node.chain_db.read().await.has_block(block.hash());
        (why, stored)
    }

    /// Each of the two halts below the window removes what was refused since the last
    /// removal, and says so; without a refusal it removes nothing and says nothing of it.
    async fn a_halt_below_the_window_removes_what_was_refused(
        storage: dugite_storage::StorageConfig,
        which: &str,
    ) {
        let (why, stored) = halt_below_the_window(storage.clone(), true).await;
        assert!(why.contains(which), "{why}");
        assert!(!stored, "removed before the halt: {why}");
        assert!(why.contains("refused: 1 since it started"), "{why}");
        assert!(!why.contains("Restart the node"), "{why}");
        let (why, stored) = halt_below_the_window(storage, false).await;
        assert!(why.contains(which), "{why}");
        assert!(stored, "{why}");
        assert!(why.contains("Restart the node"), "{why}");
        assert!(!why.contains("refused"), "{why}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_halt_below_the_window_removes_what_was_refused_lsm() {
        a_halt_below_the_window_removes_what_was_refused(
            crate::node::startup_replay_tests::lsm_storage(),
            "UTxO store snapshot saved with it",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_halt_below_the_window_removes_what_was_refused_in_memory() {
        let mut storage = dugite_storage::StorageConfig::default();
        storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
        a_halt_below_the_window_removes_what_was_refused(storage, "no canonical ledger snapshot")
            .await;
    }
}
