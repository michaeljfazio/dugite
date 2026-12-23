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
use crate::fault::{point, Step};
use crate::key::Key;
use crate::level::Level;
use crate::merge::merge_entries;
use crate::run::Run;
use crate::value::Value;

/// Merge input: sequence number and sorted entries.
type MergeInput = Vec<(usize, Vec<(Key, Option<Value>)>)>;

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

    // Gather all entries from runs to merge (source runs have lower sequence numbers)
    let mut merge_inputs: MergeInput = Vec::new();
    let mut consumed_ids: Vec<u64> = Vec::new();

    // Target level runs first (oldest, lowest sequence)
    for (seq, &run_id) in target_run_ids.iter().enumerate() {
        point(Step::CompactionRead)?;
        merge_inputs.push((seq, run_of(run_id)?.scan_all()?));
        consumed_ids.push(run_id);
    }

    // Source level runs (newer, higher sequence)
    let base_seq = target_run_ids.len();
    for (seq, &run_id) in source_run_ids.iter().enumerate() {
        point(Step::CompactionRead)?;
        merge_inputs.push((base_seq + seq, run_of(run_id)?.scan_all()?));
        consumed_ids.push(run_id);
    }

    // Determine if we should drop tombstones (only at the last level with no
    // older data below)
    let drop_tombstones = is_last_level && include_target;

    // Merge
    let merged = merge_entries(merge_inputs, drop_tombstones);

    // Write merged run
    let new_run = if merged.is_empty() {
        // Nothing to write — compaction eliminated all entries
        None
    } else {
        Some(Run::write(
            active_dir,
            new_id,
            &merged,
            page_size,
            bloom_bits_per_key,
        )?)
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
}
