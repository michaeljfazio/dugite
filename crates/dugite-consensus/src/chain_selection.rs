//! Genesis density comparison and the enumeration of fork candidates.
//!
//! Which of two chains is preferred outside Genesis mode is decided in ONE place,
//! [`crate::select_view`].

use dugite_primitives::block::Tip;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainPreference {
    PreferCurrent,
    PreferCandidate,
    Equal,
}

// ── Ouroboros Genesis density-based chain selection ──────────────────────────

/// A sliding window of block arrival slots used to compute chain density.
///
/// The Ouroboros Genesis paper defines the "genesis window" as a contiguous
/// span of `s = 3k/f` slots anchored at the intersection point of two
/// candidate chains. Within this window, the chain with more blocks (higher
/// density) wins, regardless of which chain is longer beyond the window.
///
/// This struct tracks the slots of blocks observed within one such window.
/// Slots are stored in sorted order so that stale entries (before the window
/// start) can be efficiently trimmed.
///
/// ## Invariant
///
/// Every slot in `slots` satisfies `intersection_slot < slot <= window_end`.
/// `window_end = intersection_slot + window_size`.
#[derive(Debug, Clone)]
pub struct DensityWindow {
    /// Absolute slot of the intersection point (fork origin).
    pub intersection_slot: u64,
    /// Window size in slots: `3k/f` where `k` is the security parameter
    /// and `f` is the active slot coefficient.
    pub window_size: u64,
    /// Sorted list of block slots observed within the window.
    slots: Vec<u64>,
}

impl DensityWindow {
    /// Create a new window anchored at `intersection_slot`.
    pub fn new(intersection_slot: u64, window_size: u64) -> Self {
        DensityWindow {
            intersection_slot,
            window_size,
            slots: Vec::new(),
        }
    }

    /// Return the slot at which the window closes.
    #[inline]
    pub fn end_slot(&self) -> u64 {
        self.intersection_slot.saturating_add(self.window_size)
    }

    /// Record a block at `slot`, if it falls within the open window.
    ///
    /// Blocks at or before `intersection_slot` are the shared history and
    /// are not counted — density comparison starts strictly after the fork.
    /// Blocks beyond `window_end` are ignored because the comparison only
    /// covers the genesis window.
    ///
    /// Returns `true` if the block was recorded.
    pub fn record_block(&mut self, slot: u64) -> bool {
        if slot > self.intersection_slot && slot <= self.end_slot() {
            // Maintain sorted order via insertion sort — windows are typically
            // small (a few hundred slots) and blocks arrive roughly in order.
            let pos = self.slots.partition_point(|&s| s < slot);
            self.slots.insert(pos, slot);
            true
        } else {
            false
        }
    }

    /// Number of blocks seen within the genesis window.
    #[inline]
    pub fn block_count(&self) -> u64 {
        self.slots.len() as u64
    }

    /// Returns `true` once the leading slot has passed the window end.
    ///
    /// After the window closes, density comparison is complete and normal
    /// Praos chain selection (longest-chain) resumes.
    pub fn is_closed(&self, current_tip_slot: u64) -> bool {
        current_tip_slot > self.end_slot()
    }

    /// Reset the window to a new intersection (e.g., after a rollback).
    pub fn reset(&mut self, intersection_slot: u64) {
        self.intersection_slot = intersection_slot;
        self.slots.clear();
    }

    /// Count of blocks with slot strictly less than `slot`.
    ///
    /// Used by the Genesis Density Disconnector (GDD) to clip the observed
    /// density to the genesis window boundary: only blocks whose slot falls
    /// before the window end (or some other boundary) are counted.
    #[inline]
    pub fn blocks_before(&self, slot: u64) -> u64 {
        self.slots.partition_point(|&s| s < slot) as u64
    }

    /// Returns `true` if any recorded block has slot `>= slot`.
    ///
    /// Used by GDD to detect whether a peer's suffix has progressed past
    /// the genesis window — once a block exists at or beyond the boundary,
    /// the window is effectively "heard from" for that peer.
    #[inline]
    pub fn has_block_at_or_after(&self, slot: u64) -> bool {
        self.slots.partition_point(|&s| s < slot) < self.slots.len()
    }

    /// Highest slot recorded in the window, or `None` if the window is empty.
    ///
    /// Used by GDD to compute *potential slots* — the number of unknown
    /// trailing slots between the last observed block and the window end.
    #[inline]
    pub fn head_slot(&self) -> Option<u64> {
        self.slots.last().copied()
    }

    /// Total number of blocks recorded in the window.
    ///
    /// An alias for [`block_count`](Self::block_count) provided for clarity
    /// in GDD contexts where the value represents the full suffix length
    /// rather than just the clipped count up to a boundary slot.
    #[inline]
    pub fn total_block_count(&self) -> u64 {
        self.slots.len() as u64
    }
}

/// Snapshot of CSJ objector dissent data used to enrich GDD density comparisons.
///
/// When a CSJ jumper cannot find the dynamo's jump point on its own chain it
/// becomes an *objector* and performs a binary-search bisection to locate the
/// precise fork point.  At bisection completion the orchestrator has:
///
/// - The fork point (slot + hash) where the two chains diverge.
/// - The number of blocks the objector's chain places in the genesis window
///   above the fork point.
/// - The estimated number of blocks the dynamo's chain places in the same window.
///
/// This struct carries those counts into [`GenesisDensityComparator::compare_with_csj`]
/// so that the GDD verdict is based on the actual CSJ bisection output rather than
/// only on the online density windows maintained by the GSM.
///
/// ## Haskell correspondence
///
/// Matches the dissent snapshot produced by `csjGsmHandler` in
/// `Ouroboros.Consensus.Genesis.Governor`: after bisection the objector's
/// block count and the dynamo's block count within the genesis window are
/// compared directly (integer comparison, no floating point).
#[derive(Debug, Clone, Copy)]
pub struct CsjDissent {
    /// Number of blocks the objector's chain places in the genesis window
    /// above the fork point.
    pub objector_blocks: u64,
    /// Number of blocks the dynamo's chain places in the genesis window
    /// above the fork point (may be a conservative estimate until Phase D).
    pub dynamo_blocks: u64,
}

impl CsjDissent {
    /// Create a new dissent snapshot.
    pub fn new(objector_blocks: u64, dynamo_blocks: u64) -> Self {
        CsjDissent {
            objector_blocks,
            dynamo_blocks,
        }
    }

    /// Returns `true` when the dynamo chain is at least as dense as the objector.
    ///
    /// Matches Haskell's GDD outcome: `dynamo_blocks >= objector_blocks` → adopt dynamo.
    pub fn dynamo_wins(&self) -> bool {
        self.dynamo_blocks >= self.objector_blocks
    }
}

/// Density-based chain selection for Ouroboros Genesis.
///
/// During initial sync the node may receive two competing chains that diverge
/// at a common intersection point. Within the `s = 3k/f` slot genesis window
/// immediately following that intersection, a denser chain is preferred over a
/// sparser one — even if the sparse chain is longer beyond the window. This
/// prevents an adversary from presenting a long-but-empty chain to stall the
/// honest node.
///
/// Once the window closes (the current tip slot has passed `intersection +
/// window_size`) or the GSM transitions to `CaughtUp`, normal Praos
/// longest-chain selection is used instead.
///
/// ## Algorithm (matching Haskell `ChainSel` in `ouroboros-consensus`)
///
/// Given chains A and B diverging at slot `I`:
///
/// 1. Count blocks in `(I, I + s]` for each chain → `density_A`, `density_B`
/// 2. If `density_A > density_B` → prefer A
/// 3. If `density_A < density_B` → prefer B
/// 4. If equal density → fall back to standard Praos tiebreaker (longest chain)
///
/// The `GenesisDensityComparator` operates on a snapshot of two density
/// windows at the moment of comparison. It is deliberately stateless so it
/// can be called from multiple contexts without lock contention.
pub struct GenesisDensityComparator {
    /// Genesis window size in slots (`3k/f`).
    pub window_size: u64,
}

impl GenesisDensityComparator {
    /// Construct a comparator for the given genesis window size.
    ///
    /// `window_size` should be `3 * k / f` rounded to the nearest integer,
    /// where `k` is the security parameter and `f` is the active slot
    /// coefficient from the Shelley genesis.
    pub fn new(window_size: u64) -> Self {
        GenesisDensityComparator { window_size }
    }

    /// Compare two chains by density within the genesis window.
    ///
    /// `intersection_slot` — the last slot shared by both chains.
    /// `current_blocks_in_window` — blocks in `(I, I+s]` on the current chain.
    /// `candidate_blocks_in_window` — blocks in `(I, I+s]` on the candidate chain.
    /// `candidate_tip` — used to fall back to Praos if the window is closed.
    /// `current_praos_tip` — used for Praos fallback.
    ///
    /// Returns a `ChainPreference` according to Genesis density rules.
    pub fn compare(
        &self,
        intersection_slot: u64,
        current_blocks_in_window: u64,
        candidate_blocks_in_window: u64,
        candidate_tip: &Tip,
        current_praos_tip: &Tip,
    ) -> ChainPreference {
        // Determine whether the window is still open.
        // We use the candidate's tip slot as the "furthest point" — if the
        // candidate is still inside the window, the comparison is live.
        let window_end = intersection_slot.saturating_add(self.window_size);
        let candidate_slot = candidate_tip.point.slot().map(|s| s.0).unwrap_or(0);
        let current_slot = current_praos_tip.point.slot().map(|s| s.0).unwrap_or(0);

        // If neither chain has reached the window yet, we cannot make a density
        // judgement — fall back to Praos (no block beats genesis).
        if candidate_slot <= intersection_slot && current_slot <= intersection_slot {
            return ChainPreference::Equal;
        }

        // If both chains have fully passed the window end AND both have the
        // same block count within the window, fall back to Praos length.
        // This prevents Genesis from permanently overriding Praos selection
        // once the window is behind us.
        let window_closed_current = current_slot > window_end;
        let window_closed_candidate = candidate_slot > window_end;

        if window_closed_current && window_closed_candidate {
            // Window is behind both chains — compare by density then length.
            return self.density_then_length(
                current_blocks_in_window,
                candidate_blocks_in_window,
                current_praos_tip,
                candidate_tip,
            );
        }

        // Window is still open for at least one chain — compare partial density.
        // Normalize to the same observed slot range so that a chain that has
        // simply seen more slots does not win unfairly.
        //
        // The window spans `(intersection_slot, window_end]` — at most
        // `window_size` slots. A chain that has only produced `n` blocks in
        // `m` of those slots cannot be compared fairly with one that has
        // produced `n'` blocks in `m'` slots when `m ≠ m'`.  We therefore
        // compare using cross-multiplication on the observed slot spans.
        let current_observed = current_slot
            .saturating_sub(intersection_slot)
            .min(self.window_size);
        let candidate_observed = candidate_slot
            .saturating_sub(intersection_slot)
            .min(self.window_size);

        // Guard: if neither chain has produced any observed slots past the
        // intersection, they are equal.
        if current_observed == 0 && candidate_observed == 0 {
            return ChainPreference::Equal;
        }

        // Cross-multiply to compare rates without floating point:
        //   candidate_density > current_density
        //   ⟺ candidate_blocks / candidate_observed > current_blocks / current_observed
        //   ⟺ candidate_blocks * current_observed > current_blocks * candidate_observed
        //
        // Use u128 to prevent overflow (block counts and slot counts are u64).
        let lhs = (candidate_blocks_in_window as u128) * (current_observed as u128);
        let rhs = (current_blocks_in_window as u128) * (candidate_observed as u128);

        match lhs.cmp(&rhs) {
            std::cmp::Ordering::Greater => ChainPreference::PreferCandidate,
            std::cmp::Ordering::Less => ChainPreference::PreferCurrent,
            std::cmp::Ordering::Equal => {
                // Equal density — fall back to Praos length comparison.
                self.length_comparison(current_praos_tip, candidate_tip)
            }
        }
    }

    /// Compare density once the window is fully behind both chains, then fall
    /// back to Praos length if densities are equal.
    fn density_then_length(
        &self,
        current_in_window: u64,
        candidate_in_window: u64,
        current_tip: &Tip,
        candidate_tip: &Tip,
    ) -> ChainPreference {
        match candidate_in_window.cmp(&current_in_window) {
            std::cmp::Ordering::Greater => ChainPreference::PreferCandidate,
            std::cmp::Ordering::Less => ChainPreference::PreferCurrent,
            std::cmp::Ordering::Equal => self.length_comparison(current_tip, candidate_tip),
        }
    }

    /// Praos longest-chain fallback (block number comparison).
    fn length_comparison(&self, current: &Tip, candidate: &Tip) -> ChainPreference {
        if candidate.block_number > current.block_number {
            ChainPreference::PreferCandidate
        } else if candidate.block_number < current.block_number {
            ChainPreference::PreferCurrent
        } else {
            ChainPreference::Equal
        }
    }

    /// Compare two chains using a CSJ bisection dissent snapshot.
    ///
    /// This variant is used when CSJ bisection has completed
    /// and has exact block counts for both the objector and dynamo chains within
    /// the genesis window above the fork point.  Because the CSJ dissection
    /// process already localises the fork point precisely, we skip the
    /// partial-window normalisation used by [`compare`] and compare the raw
    /// block counts directly — matching Haskell's GDD outcome computation.
    ///
    /// ## Fallback to Praos
    ///
    /// When both block counts are equal the method falls back to the standard
    /// Praos longest-chain comparison, consistent with the non-CSJ path.
    ///
    /// ## Arguments
    ///
    /// - `dissent`: block counts from the bisection snapshot.
    /// - `candidate_tip`: tip of the candidate (objector) chain — used for
    ///   Praos fallback.
    /// - `current_praos_tip`: tip of the current (dynamo) chain.
    ///
    /// ## Returns
    ///
    /// `ChainPreference::PreferCurrent` when the dynamo wins (adopt dynamo),
    /// `ChainPreference::PreferCandidate` when the objector wins,
    /// `ChainPreference::Equal` when counts are equal and lengths are equal.
    pub fn compare_with_csj(
        &self,
        dissent: CsjDissent,
        candidate_tip: &Tip,
        current_praos_tip: &Tip,
    ) -> ChainPreference {
        match dissent.dynamo_blocks.cmp(&dissent.objector_blocks) {
            std::cmp::Ordering::Greater => {
                // Dynamo is strictly denser — keep dynamo chain (current).
                ChainPreference::PreferCurrent
            }
            std::cmp::Ordering::Less => {
                // Objector is strictly denser — switch to objector (candidate).
                ChainPreference::PreferCandidate
            }
            std::cmp::Ordering::Equal => {
                // Equal density — fall back to Praos length comparison.
                self.length_comparison(current_praos_tip, candidate_tip)
            }
        }
    }

    /// Compute the genesis window size from protocol parameters.
    ///
    /// `s = 3k/f` where `k` is the security parameter (typically 2160 for
    /// mainnet) and `f` is the active slot coefficient (typically 0.05).
    ///
    /// For mainnet: `3 * 2160 / 0.05 = 129_600` slots (36 hours).
    /// For preview: `3 * 2160 / 0.05 = 129_600` slots (36 hours).
    ///
    /// The result is truncated to `u64`. Callers should pass the values
    /// directly from the Shelley genesis.
    pub fn window_size_from_params(security_param_k: u64, active_slot_coeff: (u64, u64)) -> u64 {
        if active_slot_coeff.0 == 0 || active_slot_coeff.1 == 0 {
            return 0;
        }
        crate::stability_window_slots(security_param_k, active_slot_coeff)
    }
}

// ── Maximal candidates ────────────────────────────────────────────────────────
//
// `Paths.hs:maximalCandidates` over `ChainFragment`s. `dugite-consensus` does not
// depend on `dugite-storage` (that would be a dependency cycle), so the caller
// supplies the successor index through `SuccessorProvider`.

use crate::chain_fragment::ChainFragment;

// ── SuccessorProvider trait ───────────────────────────────────────────────────

/// Abstraction over the VolatileDB successor index.
///
/// This trait allows `maximal_candidates` to be independent of the
/// `dugite-storage` crate, avoiding a circular dependency.  The concrete
/// implementation for `VolatileDB` lives in `dugite-storage` (or `dugite-node`)
/// and is injected at the call site.
///
/// # Contract
///
/// - `successors_of(hash)` returns the hashes of all blocks whose `prev_hash`
///   equals `hash`.  An empty slice means `hash` is a leaf in the DAG.
/// - `header_of(hash)` returns the `BlockHeader` for the block with that hash,
///   or `None` if the block is not in the volatile window.
///
/// Implementors must return slices/values only for blocks that are currently
/// in VolatileDB.  The ImmutableDB portion of the chain is represented by
/// the `anchor` parameter passed to `maximal_candidates`.
pub trait SuccessorProvider {
    /// Return the hashes of all volatile blocks whose parent is `parent_hash`.
    fn successors_of(
        &self,
        parent_hash: &dugite_primitives::hash::Hash32,
    ) -> Vec<dugite_primitives::hash::Hash32>;

    /// Return the `BlockHeader` for a volatile block, or `None` if unknown.
    fn header_of(
        &self,
        hash: &dugite_primitives::hash::Hash32,
    ) -> Option<dugite_primitives::block::BlockHeader>;
}

// ── maximal_candidates ───────────────────────────────────────────────────────

/// Compute all maximal chain paths through the VolatileDB that include
/// `new_block_hash`.
///
/// A *maximal* path is one that cannot be extended further within VolatileDB —
/// i.e. it ends at a leaf (a block with no successors).  This matches Haskell's
/// `maximalCandidates` in `Ouroboros.Consensus.Storage.ChainDB.Impl.Paths`.
///
/// # Algorithm
///
/// 1. Walk *backward* from `new_block_hash` toward `immutable_tip` to collect
///    the prefix of the chain that connects the new block to the anchor.
/// 2. Walk *forward* from `new_block_hash` through all successor paths (DFS),
///    collecting every leaf.
/// 3. For each leaf, build a `ChainFragment` anchored at `immutable_tip`
///    containing the full path: prefix + suffix ending at the leaf.
///
/// # Why include all forward paths?
///
/// A single new block can unlock multiple maximal paths if earlier fork blocks
/// are already in VolatileDB and the new block is their shared parent.  We must
/// evaluate all of them to find the globally preferred chain.
///
/// # Empty result
///
/// Returns an empty `Vec` if `new_block_hash` is not reachable from
/// `immutable_tip` within VolatileDB (e.g. a disconnected block).
///
/// # Haskell Reference
///
/// ```text
/// maximalCandidates :: VolatileDB m blk -> Point blk -> [BlockNo] -> m [AnchoredFragment (Header blk)]
/// ```
/// in `ouroboros-consensus/src/ouroboros-consensus/Ouroboros/Consensus/Storage/ChainDB/Impl/Paths.hs`
pub fn maximal_candidates(
    immutable_tip: &dugite_primitives::block::Point,
    provider: &dyn SuccessorProvider,
    new_block_hash: &dugite_primitives::hash::Hash32,
) -> Vec<ChainFragment> {
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;

    // Step 1: Walk backward from new_block_hash to immutable_tip.
    // Collect the ordered prefix of headers (oldest first) that connects
    // the immutable anchor to the new block.
    let prefix: Vec<dugite_primitives::block::BlockHeader> = {
        let mut headers = Vec::new();
        let mut current = *new_block_hash;
        loop {
            match provider.header_of(&current) {
                None => {
                    // Block not in VolatileDB — disconnected chain, abort.
                    return Vec::new();
                }
                Some(hdr) => {
                    let is_anchored = match immutable_tip {
                        Point::Origin => {
                            // Anchored at genesis: the chain is rooted at a
                            // block whose prev_hash is the zero hash.
                            hdr.prev_hash == Hash32::ZERO
                        }
                        Point::Specific(_, anchor_hash) => hdr.prev_hash == *anchor_hash,
                    };
                    headers.push(hdr.clone());
                    if is_anchored || hdr.prev_hash == current {
                        // Reached the anchor or detected a cycle (safety guard).
                        break;
                    }
                    current = hdr.prev_hash;
                }
            }
        }
        headers.reverse(); // oldest first
        headers
    };

    // If we built an empty prefix the walk didn't reach the anchor.
    // Return nothing.
    if prefix.is_empty() {
        return Vec::new();
    }

    // Step 2: Walk forward from new_block_hash through all successor paths.
    // We enumerate every maximal path (leaf) reachable from new_block_hash.
    //
    // We use an iterative DFS.  Each stack entry is a partial suffix
    // (most-recent header last).  When a node has no successors we record the
    // completed suffix as a leaf.
    let mut leaf_suffixes: Vec<Vec<dugite_primitives::block::BlockHeader>> = Vec::new();

    // Stack: (current_hash, headers_accumulated_so_far_in_this_path)
    let mut stack: Vec<(Hash32, Vec<dugite_primitives::block::BlockHeader>)> = Vec::new();
    stack.push((*new_block_hash, Vec::new()));

    while let Some((hash, mut path)) = stack.pop() {
        if let Some(hdr) = provider.header_of(&hash) {
            let succs = provider.successors_of(&hash);
            if succs.is_empty() {
                // Leaf node — this is a maximal tip.
                path.push(hdr);
                leaf_suffixes.push(path);
            } else {
                path.push(hdr);
                for succ_hash in succs {
                    stack.push((succ_hash, path.clone()));
                }
            }
        }
        // If header_of returns None for a successor, that path is orphaned;
        // we simply don't emit it.
    }

    // Step 3: Build one ChainFragment per leaf.
    leaf_suffixes
        .into_iter()
        .map(|suffix| {
            // Full ordered path: prefix (up to new_block) + suffix starting at new_block.
            // The prefix already ends with the new block's header.  The suffix
            // starts with the new block (DFS includes it), so we skip it to avoid
            // duplication.
            let mut all_headers: Vec<dugite_primitives::block::BlockHeader> = prefix.to_vec();
            // Skip the first element of suffix (it duplicates new_block_hash).
            all_headers.extend(suffix.into_iter().skip(1));
            ChainFragment::from_headers(immutable_tip.clone(), all_headers)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};

    fn make_tip(block_no: u64, slot: u64) -> Tip {
        Tip {
            point: Point::Specific(SlotNo(slot), Hash32::from_bytes([block_no as u8; 32])),
            block_number: BlockNo(block_no),
        }
    }

    // -----------------------------------------------------------------------
    // Genesis density: DensityWindow tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_density_window_records_within_range() {
        // Window: (100, 600]
        let mut w = DensityWindow::new(100, 500);
        assert!(!w.record_block(100)); // at intersection — not counted
        assert!(w.record_block(101)); // just inside
        assert!(w.record_block(600)); // right at end
        assert!(!w.record_block(601)); // just outside
        assert_eq!(w.block_count(), 2);
    }

    #[test]
    fn test_density_window_sorted_insertion() {
        let mut w = DensityWindow::new(0, 1000);
        w.record_block(300);
        w.record_block(100);
        w.record_block(200);
        // Slots should be sorted
        assert_eq!(w.slots, vec![100, 200, 300]);
    }

    #[test]
    fn test_density_window_is_closed() {
        let w = DensityWindow::new(1000, 500); // window ends at 1500
        assert!(!w.is_closed(1500)); // at end — window still includes this slot
        assert!(w.is_closed(1501)); // just past end
        assert!(!w.is_closed(999)); // well before end
    }

    #[test]
    fn test_density_window_reset() {
        let mut w = DensityWindow::new(100, 500);
        w.record_block(200);
        w.record_block(300);
        assert_eq!(w.block_count(), 2);

        w.reset(500);
        assert_eq!(w.intersection_slot, 500);
        assert_eq!(w.block_count(), 0);
        assert!(!w.record_block(200)); // old slot — below new intersection
        assert!(w.record_block(600)); // new window valid
    }

    #[test]
    fn test_density_window_end_slot_overflow_safe() {
        // intersection near u64::MAX should not panic
        let w = DensityWindow::new(u64::MAX - 10, 100);
        assert_eq!(w.end_slot(), u64::MAX); // saturating_add caps at MAX
    }

    #[test]
    fn test_density_window_blocks_before() {
        let mut dw = DensityWindow::new(0, 100);
        dw.record_block(10);
        dw.record_block(20);
        dw.record_block(30);
        dw.record_block(40);
        assert_eq!(dw.blocks_before(25), 2);
        assert_eq!(dw.blocks_before(10), 0);
        assert_eq!(dw.blocks_before(11), 1);
        assert_eq!(dw.blocks_before(100), 4);
        assert_eq!(dw.blocks_before(0), 0);
    }

    #[test]
    fn test_density_window_has_block_at_or_after() {
        let mut dw = DensityWindow::new(0, 100);
        dw.record_block(10);
        dw.record_block(20);
        assert!(dw.has_block_at_or_after(15));
        assert!(dw.has_block_at_or_after(20));
        assert!(!dw.has_block_at_or_after(21));
        assert!(dw.has_block_at_or_after(1));
    }

    #[test]
    fn test_density_window_head_slot() {
        let mut dw = DensityWindow::new(0, 100);
        assert_eq!(dw.head_slot(), None);
        dw.record_block(10);
        dw.record_block(5);
        dw.record_block(20);
        assert_eq!(dw.head_slot(), Some(20));
    }

    #[test]
    fn test_density_window_total_block_count() {
        let mut dw = DensityWindow::new(0, 50);
        assert_eq!(dw.total_block_count(), 0);
        dw.record_block(10);
        dw.record_block(20);
        dw.record_block(30);
        dw.record_block(60); // outside window, rejected
        assert_eq!(dw.total_block_count(), 3);
    }

    // -----------------------------------------------------------------------
    // Genesis density: GenesisDensityComparator tests
    // -----------------------------------------------------------------------

    fn make_tip_at_slot(block_no: u64, slot: u64) -> Tip {
        make_tip(block_no, slot)
    }

    #[test]
    fn test_genesis_dense_candidate_wins() {
        // Intersection at slot 1000, window = 5000 slots (closes at 6000).
        // Current chain: 10 blocks in 5000 observed slots.
        // Candidate chain: 50 blocks in 5000 observed slots (much denser).
        let cmp = GenesisDensityComparator::new(5000);
        let current_tip = make_tip_at_slot(10, 6000);
        let candidate_tip = make_tip_at_slot(50, 6000);

        let result = cmp.compare(1000, 10, 50, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCandidate,
            "Denser candidate should win"
        );
    }

    #[test]
    fn test_genesis_sparse_candidate_loses() {
        // Intersection at slot 1000, window = 5000 slots.
        // Current chain: 50 blocks (dense), candidate: 10 blocks (sparse).
        let cmp = GenesisDensityComparator::new(5000);
        let current_tip = make_tip_at_slot(50, 6000);
        let candidate_tip = make_tip_at_slot(10, 6000);

        let result = cmp.compare(1000, 50, 10, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCurrent,
            "Sparser candidate should lose"
        );
    }

    #[test]
    fn test_genesis_equal_density_falls_back_to_length() {
        // Both chains have identical density. Candidate is longer — should win.
        let cmp = GenesisDensityComparator::new(5000);
        let current_tip = make_tip_at_slot(50, 6100);
        let candidate_tip = make_tip_at_slot(55, 6200); // longer

        // 50 blocks in 5000 slots vs 50 blocks in 5000 slots (equal density)
        let result = cmp.compare(1000, 50, 50, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCandidate,
            "Equal density: longer chain (55 blocks) should win"
        );
    }

    #[test]
    fn test_genesis_equal_density_equal_length() {
        // Identical density and length → Equal.
        let cmp = GenesisDensityComparator::new(5000);
        let current_tip = make_tip_at_slot(50, 6000);
        let candidate_tip = make_tip_at_slot(50, 6000);

        let result = cmp.compare(1000, 50, 50, &candidate_tip, &current_tip);
        assert_eq!(result, ChainPreference::Equal);
    }

    #[test]
    fn test_genesis_neither_chain_in_window_yet() {
        // Both chains are still at the intersection — no data to compare.
        let cmp = GenesisDensityComparator::new(5000);
        let current_tip = make_tip_at_slot(0, 1000);
        let candidate_tip = make_tip_at_slot(0, 1000);

        let result = cmp.compare(1000, 0, 0, &candidate_tip, &current_tip);
        assert_eq!(result, ChainPreference::Equal);
    }

    #[test]
    fn test_genesis_partial_window_cross_multiply() {
        // Window = 1000 slots, intersection = 0.
        // Current: 5 blocks, observed 500 slots (rate = 1/100).
        // Candidate: 6 blocks, observed 1000 slots (rate = 6/1000 = 3/500).
        // Rate C: 5/500 = 1/100 = 10/1000
        // Rate K: 6/1000
        // 10/1000 > 6/1000, so current is denser → PreferCurrent
        let cmp = GenesisDensityComparator::new(1000);
        let current_tip = make_tip_at_slot(5, 500); // 500 observed slots
        let candidate_tip = make_tip_at_slot(6, 1000); // 1000 observed slots

        // cross-mult: candidate(6) * current_obs(500) = 3000
        //             current(5) * candidate_obs(1000) = 5000
        // 3000 < 5000 → PreferCurrent
        let result = cmp.compare(0, 5, 6, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCurrent,
            "Current chain is denser per observed slot"
        );
    }

    #[test]
    fn test_genesis_window_size_from_params_mainnet() {
        // Mainnet: k=2160, f=0.05 → 3*2160/0.05 = 129_600
        let s = GenesisDensityComparator::window_size_from_params(2160, (1, 20));
        assert_eq!(s, 129_600, "Mainnet genesis window should be 129_600 slots");
    }

    /// The genesis window is `computeStabilityWindow k asc` for the genesis's own exact
    /// coefficient (cardano-ledger `Shelley/StabilityWindow.hs` L18-21), not a 1/20 default.
    #[test]
    fn test_genesis_window_size_uses_the_genesis_coefficient() {
        for (f, want) in [
            ((1u64, 10u64), 64_800u64),
            ((1, 3), 19_440),
            ((499_999, 10_000_000), 129_601),
        ] {
            assert_eq!(
                GenesisDensityComparator::window_size_from_params(2160, f),
                want,
                "f = {f:?}"
            );
        }
    }

    #[test]
    fn test_genesis_window_size_zero_f() {
        // Zero active slot coefficient should not panic
        let s = GenesisDensityComparator::window_size_from_params(2160, (0, 1));
        assert_eq!(s, 0);
    }

    #[test]
    fn test_genesis_longer_sparse_loses_to_denser_shorter() {
        // This is the core security property of Ouroboros Genesis:
        // An adversary presents a longer but sparse chain. The honest chain
        // is shorter but denser. The honest chain must win.
        //
        // Honest: 100 blocks in window of 5000 slots
        // Adversary: 20 blocks in window of 5000 slots, but chain is longer
        //            beyond the window (block_no = 200 vs 100).
        let cmp = GenesisDensityComparator::new(5000);
        // After the window both chains have advanced past it.
        let honest_tip = make_tip_at_slot(100, 7000); // block 100
        let adversary_tip = make_tip_at_slot(200, 8000); // block 200 — longer!

        // Honest is current, adversary is candidate.
        // Even though adversary has block_no=200 > honest block_no=100,
        // density 100 > 20 means current (honest) should be preferred.
        let result = cmp.compare(1000, 100, 20, &adversary_tip, &honest_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCurrent,
            "Honest dense chain must beat longer sparse adversary chain"
        );
    }

    // ── CsjDissent / compare_with_csj ─────────────────────────────────────────

    /// (c) GDD verdict: dynamo wins (more blocks) → PreferCurrent
    #[test]
    fn test_csj_dissent_dynamo_wins() {
        let comparator = GenesisDensityComparator::new(129_600);
        let current_tip = make_tip(200, 10_000); // dynamo chain, longer
        let candidate_tip = make_tip(150, 8_000); // objector chain

        let dissent = CsjDissent::new(/* objector_blocks */ 30, /* dynamo_blocks   */ 50);
        assert!(
            dissent.dynamo_wins(),
            "dynamo_wins() must be true when dynamo has more blocks"
        );

        let result = comparator.compare_with_csj(dissent, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCurrent,
            "when dynamo has more blocks GDD verdict is PreferCurrent (adopt dynamo)"
        );
    }

    /// (c) GDD verdict: objector wins (more blocks) → PreferCandidate
    #[test]
    fn test_csj_dissent_objector_wins() {
        let comparator = GenesisDensityComparator::new(129_600);
        let current_tip = make_tip(200, 10_000); // dynamo chain
        let candidate_tip = make_tip(210, 10_500); // objector chain, longer

        let dissent = CsjDissent::new(/* objector_blocks */ 70, /* dynamo_blocks   */ 40);
        assert!(
            !dissent.dynamo_wins(),
            "dynamo_wins() must be false when objector has more blocks"
        );

        let result = comparator.compare_with_csj(dissent, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCandidate,
            "when objector has more blocks GDD verdict is PreferCandidate (switch to objector)"
        );
    }

    /// (c) GDD verdict: equal density → fall back to Praos length comparison
    #[test]
    fn test_csj_dissent_equal_density_praos_fallback() {
        let comparator = GenesisDensityComparator::new(129_600);

        // candidate (objector) is longer
        let current_tip = make_tip(100, 5_000);
        let candidate_tip = make_tip(150, 7_000);

        let dissent = CsjDissent::new(
            /* objector_blocks */ 50, /* dynamo_blocks   */ 50, // equal
        );

        // Equal density → fall back to Praos; candidate is longer → PreferCandidate.
        let result = comparator.compare_with_csj(dissent, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::PreferCandidate,
            "equal density falls back to Praos length; longer candidate wins"
        );
    }

    /// (c) GDD verdict: equal density, equal length → Equal
    #[test]
    fn test_csj_dissent_equal_density_equal_length() {
        let comparator = GenesisDensityComparator::new(129_600);

        let current_tip = make_tip(100, 5_000);
        let candidate_tip = make_tip(100, 5_000); // same block number

        let dissent = CsjDissent::new(25, 25); // equal

        let result = comparator.compare_with_csj(dissent, &candidate_tip, &current_tip);
        assert_eq!(
            result,
            ChainPreference::Equal,
            "equal density and equal length → Equal"
        );
    }

    /// CsjDissent: equal counts → dynamo_wins returns true (adopted on tie)
    #[test]
    fn test_csj_dissent_equal_counts_dynamo_wins_tie() {
        let dissent = CsjDissent::new(50, 50);
        assert!(
            dissent.dynamo_wins(),
            "dynamo_wins() must be true on equal counts (dynamo_blocks >= objector_blocks)"
        );
    }
}
