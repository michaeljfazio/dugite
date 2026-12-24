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

    // Determine if we should drop tombstones (only at the last level with no
    // older data below)
    let drop_tombstones = is_last_level && include_target;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::Key;
    use crate::merge::merge_entries;
    use crate::value::Value;
    use proptest::prelude::*;
    use std::fs;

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
        ) {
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
            let expected = merge_entries(in_memory, target.is_some());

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
            prop_assert_eq!(done.consumed.len(), runs.len());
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
