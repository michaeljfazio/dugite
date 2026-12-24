//! Lazy levelling compaction strategy.
//!
//! - Levels 0..n-1: tiering — up to T runs per level (T = size_ratio, default 4)
//! - Level n (last): levelling — at most 1 run (new data is merged with existing)
//!
//! When level i reaches T runs, all runs at level i are merged into a single
//! run and pushed to level i+1. If level i+1 is the last level, the merge
//! includes the existing run at that level (full merge / levelling), but
//! only once the incoming runs hold at least 1/T of its entries. A smaller
//! merge moves the last run one level down and lands as a tiered run above
//! it, so the tree grows a level instead of rewriting its base every T
//! flushes. Level sizes then grow by about T per level.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::level::Level;
use crate::merge::Merge;
use crate::run::Run;

/// Check if any level needs compaction and return the level index if so.
///
/// A level needs compaction when it has >= `size_ratio` runs (tiering).
pub fn find_compaction_level(levels: &[Level], size_ratio: usize) -> Option<usize> {
    for (i, level) in levels.iter().enumerate() {
        if level.num_runs() >= size_ratio {
            return Some(i);
        }
    }
    None
}

/// Parameters for a compaction operation. The tree's state is only read: the
/// caller takes over the result once it is durable.
pub struct CompactParams<'a> {
    pub active_dir: &'a Path,
    pub levels: &'a [Level],
    pub runs: &'a HashMap<u64, Arc<Run>>,
    /// The id of the merged run.
    pub new_id: u64,
    pub page_size: usize,
    pub bloom_bits_per_key: usize,
    /// T: the runs a tiered level holds before it is merged down, and the
    /// size ratio between adjacent levels.
    pub size_ratio: usize,
}

/// What a compaction produced.
pub struct Compaction {
    /// The levels with the merged run in place of the consumed ones.
    pub levels: Vec<Level>,
    /// The runs that were merged.
    pub consumed: Vec<u64>,
    /// The merged run, or `None` when no entry was left.
    pub new_run: Option<Run>,
}

/// Perform a compaction at the given level.
///
/// Merges all runs at `level_idx` into a single run, and places the result
/// at `level_idx + 1`. If the target level is the last level and already has
/// a run, that run is included in the merge (levelling behavior).
///
/// The inputs are read and the output is written page by page: what is held in
/// memory is one page of each run, one of the output, and the output's index and
/// bloom filter with 16 bytes for each input entry to build it from.
///
/// Nothing of the tree is changed, whether this succeeds or fails; a failure
/// can leave files of the new run, which the caller deletes. The consumed runs'
/// files are NOT deleted: the caller must save a manifest that no longer names
/// them (and fsync it) first, then delete them with [`Run::delete_files`].
pub fn compact_level(params: &CompactParams<'_>, level_idx: usize) -> Result<Compaction> {
    let CompactParams {
        active_dir,
        levels,
        runs,
        new_id,
        page_size,
        bloom_bits_per_key,
        size_ratio,
    } = *params;
    let params_size_ratio = size_ratio.max(1);
    let mut levels = levels.to_vec();
    // A run the levels name and the tree does not hold: merging without it
    // would drop its keys for good.
    let run_of = |id: u64| {
        runs.get(&id)
            .ok_or_else(|| Error::Manifest(format!("run {id} is named by a level but not open")))
    };

    // Ensure the target level exists
    let target_level = level_idx + 1;
    while levels.len() <= target_level {
        levels.push(Level::new(levels.len()));
    }

    // Collect run IDs to merge from the source level
    let source_run_ids: Vec<u64> = levels[level_idx].run_ids.clone();

    // Check if target level has runs to include (levelling on last level)
    let is_last_level = target_level == levels.len() - 1
        || (target_level + 1 < levels.len()
            && levels[target_level + 1..].iter().all(|l| l.is_empty()));
    let mut include_target = is_last_level && !levels[target_level].is_empty();
    if include_target {
        // Levelling into the last level rewrites its whole run. Do that only
        // once the incoming data is at least 1/T of it; until then the base
        // moves one level down and the merge lands as a tiered run above it.
        // Without this the tree never grows past two levels, and the base is
        // rewritten every T flushes: each store snapshot (a flush) then pins
        // a base generation of its own.
        let entries = |ids: &[u64]| -> Result<usize> {
            ids.iter().map(|&id| Ok(run_of(id)?.entry_count)).sum()
        };
        let incoming = entries(&levels[level_idx].run_ids)?;
        let base = entries(&levels[target_level].run_ids)?;
        if base > incoming.saturating_mul(params_size_ratio) {
            levels.insert(target_level, Level::new(target_level));
            for (i, level) in levels.iter_mut().enumerate() {
                level.number = i;
            }
            include_target = false;
        }
    }
    let target_run_ids: Vec<u64> = if include_target {
        levels[target_level].run_ids.clone()
    } else {
        Vec::new()
    };

    // Oldest first: the target level's runs, then the source level's.
    let consumed_ids: Vec<u64> = target_run_ids
        .iter()
        .chain(&source_run_ids)
        .copied()
        .collect();
    let inputs = consumed_ids
        .iter()
        .map(|&id| run_of(id))
        .collect::<Result<Vec<_>>>()?;
    // Duplicate keys and dropped tombstones only make it fewer.
    let at_most = inputs.iter().map(|run| run.entry_count).sum();

    let drop_tombstones = nothing_older_remains(&levels, level_idx, &consumed_ids);

    let streams = inputs
        .iter()
        .map(|run| run.stream())
        .collect::<Result<Vec<_>>>()?;
    let mut merged = Merge::new(streams, drop_tombstones)?;

    // Write the merged run, if there is anything to write.
    let new_run = match merged.next() {
        None => None,
        first => Some(Run::write_streaming(
            active_dir,
            new_id,
            first.into_iter().chain(merged),
            at_most,
            page_size,
            bloom_bits_per_key,
        )?),
    };

    // Update level structures
    levels[level_idx].run_ids.clear();
    for &id in &target_run_ids {
        levels[target_level].remove_run(id);
    }
    if new_run.is_some() {
        levels[target_level].add_run(new_id);
    }

    Ok(Compaction {
        levels,
        consumed: consumed_ids,
        new_run,
    })
}

/// Whether no run outside the merge is older than one inside it, so that a
/// tombstone of the merge hides nothing any more and can be dropped.
///
/// `levels` are the levels the merge finds, with a last run that moves down
/// already in its new place, and `consumed` are the runs of `source` and of the
/// levels below it that are merged. The levels above `source` and the memtable
/// are newer. A snapshot is no part of this: it names runs of its own, a
/// restore replaces all runs of the tree by them, and a read view keeps the
/// runs it was taken with.
///
/// This is `mergeTypeForLevel` of lsm-tree 1.1.1.0 (`MergeSchedule.hs`), "If
/// there are no further levels provided, this level is the last one", whose
/// `MergeLastLevel` merges write no `Delete` (`shouldWriteEntry` in
/// `Merge.hs`), be there a run at that level already or not.
fn nothing_older_remains(levels: &[Level], source: usize, consumed: &[u64]) -> bool {
    let merged = |id: &u64| consumed.contains(id);
    let below = levels.iter().skip(source + 1).flat_map(|l| &l.run_ids);
    // Oldest first: the runs of the source level before the newest merged one.
    let beside = &levels[source].run_ids;
    let newest = beside.iter().rposition(merged).unwrap_or(0);
    below.chain(&beside[..newest]).all(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::Key;
    use crate::merge::merge_entries;
    use crate::value::Value;
    use proptest::prelude::*;
    use std::fs;

    /// Levels of runs, oldest run first; a run is its keys, each live or deleted.
    type Shape<'a> = &'a [&'a [&'a [(u8, bool)]]];

    /// Compact `level_idx` of a tree of `shape` with a size ratio of 2. Returns
    /// the entries of the merged run, and the levels as lists of run ids (they
    /// count from 0 in the order of `shape`, the merged run is 99).
    fn compact(shape: Shape<'_>, level_idx: usize) -> (Vec<(u8, bool)>, Vec<Vec<u64>>) {
        let dir = tempfile::tempdir().unwrap();
        let mut runs = HashMap::new();
        let mut levels = Vec::new();
        for (number, level) in shape.iter().enumerate() {
            levels.push(Level::new(number));
            for run in *level {
                let entries: Vec<(Key, Option<Value>)> = run
                    .iter()
                    .map(|&(k, live)| (Key::from([k]), live.then(|| Value::from([k]))))
                    .collect();
                let id = runs.len() as u64;
                let run = Run::write(dir.path(), id, &entries, 4096, 10).unwrap();
                levels[number].add_run(id);
                runs.insert(id, Arc::new(run));
            }
        }
        let params = CompactParams {
            active_dir: dir.path(),
            levels: &levels,
            runs: &runs,
            new_id: 99,
            page_size: 4096,
            bloom_bits_per_key: 10,
            size_ratio: 2,
        };
        let done = compact_level(&params, level_idx).unwrap();
        let entries = done.new_run.map_or(Vec::new(), |run| {
            let entries = run.scan_all().unwrap();
            assert_eq!(run.entry_count, entries.len());
            let flat = |(k, v): (Key, Option<Value>)| (k.as_bytes()[0], v.is_some());
            entries.into_iter().map(flat).collect()
        });
        (
            entries,
            done.levels.into_iter().map(|l| l.run_ids).collect(),
        )
    }

    const LIVE: bool = true;
    const GONE: bool = false;

    /// The first merge into an empty last level drops the tombstones: nothing
    /// is below that they could hide.
    #[test]
    fn a_merge_into_an_empty_last_level_drops_tombstones() {
        let (entries, levels) = compact(&[&[&[(1, LIVE), (2, LIVE)], &[(1, GONE)]]], 0);
        assert_eq!(entries, [(2, LIVE)]);
        assert_eq!(levels, [vec![], vec![99]]);

        let (entries, levels) = compact(&[&[&[(1, LIVE)], &[(1, GONE)]], &[], &[]], 0);
        assert_eq!(entries, [], "empty levels below hold nothing");
        assert_eq!(levels, [vec![], vec![], vec![]], "no entry, no run");
    }

    /// A merge that takes the last run in drops them, as it always did.
    #[test]
    fn a_merge_with_the_last_run_drops_tombstones() {
        let (entries, levels) = compact(
            &[&[&[(1, GONE)], &[(3, LIVE)]], &[&[(1, LIVE), (2, LIVE)]]],
            0,
        );
        assert_eq!(entries, [(2, LIVE), (3, LIVE)]);
        assert_eq!(levels, [vec![], vec![99]]);
    }

    /// The target level is empty and a level below it is not.
    #[test]
    fn a_merge_above_a_deeper_run_keeps_tombstones() {
        let shape: Shape<'_> = &[&[&[(1, GONE)], &[(2, LIVE)]], &[], &[&[(1, LIVE)]]];
        let (entries, levels) = compact(shape, 0);
        assert_eq!(entries, [(1, GONE), (2, LIVE)]);
        assert_eq!(levels, [vec![], vec![99], vec![2]]);
    }

    /// The target level holds a run that is not merged, as it is not the last.
    #[test]
    fn a_merge_beside_an_older_run_of_the_target_keeps_tombstones() {
        let shape: Shape<'_> = &[
            &[&[(1, GONE)], &[(2, LIVE)]],
            &[&[(1, LIVE)]],
            &[&[(5, LIVE)]],
        ];
        let (entries, levels) = compact(shape, 0);
        assert_eq!(entries, [(1, GONE), (2, LIVE)]);
        assert_eq!(levels, [vec![], vec![2, 99], vec![3]]);
    }

    /// The last run is too large to be merged and moves one level down: the
    /// target was the last level and is not any more.
    #[test]
    fn a_merge_above_a_last_run_that_moved_down_keeps_tombstones() {
        let base: Vec<(u8, bool)> = (0..5).map(|k| (k, LIVE)).collect();
        let (entries, levels) = compact(&[&[&[(1, GONE)], &[(9, LIVE)]], &[&base]], 0);
        assert_eq!(entries, [(1, GONE), (9, LIVE)]);
        assert_eq!(levels, [vec![], vec![99], vec![2]]);
    }

    /// Only an older run that stays outside the merge forbids dropping.
    #[test]
    fn a_run_left_out_of_the_merge_counts_when_it_is_older() {
        let levels = |ids: &[&[u64]]| -> Vec<Level> {
            let level = |(number, ids): (usize, &&[u64])| Level {
                number,
                run_ids: ids.to_vec(),
            };
            ids.iter().enumerate().map(level).collect()
        };
        let all = levels(&[&[7, 8], &[4, 5, 6], &[1]]);
        assert!(nothing_older_remains(&all, 1, &[1, 4, 5, 6]));
        assert!(nothing_older_remains(&all, 1, &[1, 4, 5]), "6 is newer");
        assert!(!nothing_older_remains(&all, 1, &[1, 5, 6]), "4 is older");
        assert!(
            !nothing_older_remains(&all, 1, &[1, 4, 6]),
            "5 is older than 6"
        );
        assert!(!nothing_older_remains(&all, 1, &[4, 5, 6]), "1 is below");
        assert!(
            !nothing_older_remains(&all, 0, &[7, 8, 1]),
            "level 1 is below"
        );
    }

    #[test]
    fn test_find_compaction_level() {
        let mut levels = vec![Level::new(0), Level::new(1)];
        assert!(find_compaction_level(&levels, 4).is_none());

        // Add 4 runs to level 0
        for i in 0..4 {
            levels[0].add_run(i);
        }
        assert_eq!(find_compaction_level(&levels, 4), Some(0));
    }

    #[test]
    fn test_compact_level() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        fs::create_dir_all(&active_dir).unwrap();

        let mut runs = HashMap::new();
        let mut levels = vec![Level::new(0)];
        let mut next_run_id = 0u64;

        // Create 4 runs at level 0
        for i in 0u8..4 {
            let entries: Vec<(Key, Option<Value>)> = vec![
                (Key::from([i, 0]), Some(Value::from(vec![i; 10]))),
                (Key::from([i, 1]), Some(Value::from(vec![i; 10]))),
            ];
            let run = Run::write(&active_dir, next_run_id, &entries, 4096, 10).unwrap();
            levels[0].add_run(next_run_id);
            runs.insert(next_run_id, Arc::new(run));
            next_run_id += 1;
        }

        assert_eq!(levels[0].num_runs(), 4);

        // Compact level 0
        let params = CompactParams {
            active_dir: &active_dir,
            levels: &levels,
            runs: &runs,
            new_id: next_run_id,
            page_size: 4096,
            bloom_bits_per_key: 10,
            size_ratio: 4,
        };

        let done = compact_level(&params, 0).unwrap();

        assert_eq!(done.consumed.len(), 4);
        assert!(done.levels[0].is_empty());
        assert_eq!(done.levels[1].run_ids, [next_run_id]);

        // Verify the merged run contains all entries
        let merged_run = done.new_run.unwrap();
        assert_eq!(merged_run.id, next_run_id);
        assert_eq!(merged_run.entry_count, 8); // 4 runs * 2 entries
    }

    type Entries = std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>;

    /// A sorted run: keys that other runs have too, tombstones, values from
    /// nothing to several of the 256-byte pages. It can be empty.
    fn arb_run() -> impl Strategy<Value = Entries> {
        let key = prop::collection::vec(0..4u8, 0..4);
        let value = prop_oneof![
            4 => prop::collection::vec(any::<u8>(), 0..60).prop_map(Some),
            1 => prop::collection::vec(any::<u8>(), 230..900).prop_map(Some),
            3 => Just(None),
        ];
        prop::collection::btree_map(key, value, 0..60)
    }

    fn files(dir: &Path, id: u64) -> [Vec<u8>; 3] {
        use crate::run::{run_bloom_path, run_data_path, run_index_path};
        [run_data_path, run_bloom_path, run_index_path].map(|path| fs::read(path(dir, id)).unwrap())
    }

    proptest! {
        /// The run of a compaction is, byte for byte in all three files, the one
        /// that comes of reading the inputs whole, merging them in memory with
        /// `merge_entries` and writing the result, as compactions did before.
        #[test]
        fn a_streamed_merge_writes_the_files_of_a_merge_in_memory(
            source in prop::collection::vec(arb_run(), 1..5),
            target in prop::option::of(arb_run()),
            // A run below the target, which then is not the last level: it is
            // not merged and the tombstones stay.
            below in any::<bool>(),
        ) {
            let target = target.filter(|_| !below);
            let dir = tempfile::tempdir().unwrap();
            let (page_size, bits) = (256, 10);
            let mut levels = vec![Level::new(0), Level::new(1)];
            let mut runs = HashMap::new();
            let of_level = |n: usize| move |run| (n, run);
            let all = target.iter().map(of_level(1)).chain(source.iter().map(of_level(0)));
            for (id, (level, entries)) in (0u64..).zip(all) {
                let entries: Vec<_> = entries
                    .iter()
                    .map(|(k, v)| (Key::new(k.clone()), v.clone().map(Value::new)))
                    .collect();
                let run = Run::write(dir.path(), id, &entries, page_size, bits).unwrap();
                levels[level].add_run(id);
                runs.insert(id, Arc::new(run));
            }

            let in_memory = (0..runs.len())
                .map(|id| (id, runs[&(id as u64)].scan_all().unwrap()))
                .collect();
            let expected = merge_entries(in_memory, !below);
            let inputs = runs.len();
            if below {
                let entry = (Key::from([0]), Some(Value::from([0])));
                let run = Run::write(dir.path(), 50, &[entry], page_size, bits).unwrap();
                levels.push(Level { number: 2, run_ids: vec![50] });
                runs.insert(50, Arc::new(run));
            }

            let params = CompactParams {
                active_dir: dir.path(),
                levels: &levels,
                runs: &runs,
                new_id: 100,
                page_size,
                bloom_bits_per_key: bits,
                // The target's run is always merged, however large it is.
                size_ratio: 1000,
            };
            let done = compact_level(&params, 0).unwrap();
            // A target run of any size against an empty source is moved down.
            let moved = target.as_ref().is_some_and(|t| !t.is_empty())
                && source.iter().all(|run| run.is_empty());
            prop_assume!(!moved);
            prop_assert_eq!(done.consumed.len(), inputs);
            prop_assert_eq!(done.new_run.is_some(), !expected.is_empty());
            if let Some(run) = done.new_run {
                let old = Run::write(dir.path(), 200, &expected, page_size, bits).unwrap();
                prop_assert_eq!(files(dir.path(), 100), files(dir.path(), 200));
                prop_assert_eq!(run.entry_count, old.entry_count);
                prop_assert_eq!(run.page_count, old.page_count);
            } else {
                prop_assert!(!crate::run::run_data_path(dir.path(), 100).exists());
            }
        }
    }
}
