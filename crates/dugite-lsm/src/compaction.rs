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
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::level::Level;
use crate::merge::{Merge, Merged};
use crate::run::{Run, RunStream, RunWriter};
use crate::sstable::page::Page;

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

/// Which runs a merge takes and where its output goes, decided when it starts.
///
/// Until it ends the levels go on naming its inputs, for reads, for snapshots and
/// in the manifest. What can change meanwhile is that newer runs are added to
/// level 0: no other merge runs beside this one.
pub struct MergePlan {
    /// The level whose runs are merged down.
    source: usize,
    /// The level below it, which gets the output.
    target: usize,
    /// The last run is too large to be merged: it moves down, and `target` is a
    /// new level above it.
    moves_last_down: bool,
    /// The runs to merge, oldest first.
    pub consumed: Vec<u64>,
    drop_tombstones: bool,
}

impl MergePlan {
    /// Plan the merge of all runs at level `source` into a single run one level
    /// down. If that is the last level and already has a run, that run is included
    /// in the merge (levelling behavior).
    ///
    /// `size_ratio` is T: the runs a tiered level holds before it is merged down,
    /// and the size ratio between adjacent levels.
    pub fn new(
        levels: &[Level],
        runs: &HashMap<u64, Arc<Run>>,
        source: usize,
        size_ratio: usize,
    ) -> Result<Self> {
        let target = source + 1;
        let below = |from: usize| levels.iter().skip(from).flat_map(|l| &l.run_ids);

        // Check if target level has runs to include (levelling on last level)
        let of_target: Vec<u64> = levels.get(target).map_or(vec![], |l| l.run_ids.clone());
        let mut include_target = !of_target.is_empty() && below(target + 1).next().is_none();
        let mut moves_last_down = false;
        if include_target {
            // Levelling into the last level rewrites its whole run. Do that only
            // once the incoming data is at least 1/T of it; until then the base
            // moves one level down and the merge lands as a tiered run above it.
            // Without this the tree never grows past two levels, and the base is
            // rewritten every T flushes: each store snapshot (a flush) then pins
            // a base generation of its own.
            let entries = |ids: &[u64]| -> Result<usize> {
                ids.iter()
                    .map(|&id| Ok(run_of(runs, id)?.entry_count))
                    .sum()
            };
            let incoming = entries(&levels[source].run_ids)?;
            if entries(&of_target)? > incoming.saturating_mul(size_ratio.max(1)) {
                moves_last_down = true;
                include_target = false;
            }
        }

        // Oldest first: the target level's runs, then the source level's.
        let of_source = &levels[source].run_ids;
        let consumed: Vec<u64> = of_target
            .iter()
            .filter(|_| include_target)
            .chain(of_source)
            .copied()
            .collect();
        Ok(MergePlan {
            source,
            target,
            moves_last_down,
            drop_tombstones: nothing_older_remains(levels, source, &consumed),
            consumed,
        })
    }

    /// `levels`, those of the tree when the merge has ended, with `output` in the
    /// place of the runs it was made of.
    pub fn apply(&self, levels: &[Level], output: Option<u64>) -> Vec<Level> {
        let mut levels = levels.to_vec();
        while levels.len() <= self.target {
            levels.push(Level::new(levels.len()));
        }
        if self.moves_last_down {
            levels.insert(self.target, Level::new(self.target));
            for (i, level) in levels.iter_mut().enumerate() {
                level.number = i;
            }
        }
        for level in &mut levels[self.source..=self.target] {
            level.run_ids.retain(|id| !self.consumed.contains(id));
        }
        if let Some(id) = output {
            levels[self.target].add_run(id);
        }
        levels
    }
}

/// The open run `id`, which a level names. Merging without it would drop its keys
/// for good.
fn run_of(runs: &HashMap<u64, Arc<Run>>, id: u64) -> Result<&Arc<Run>> {
    runs.get(&id)
        .ok_or_else(|| Error::Manifest(format!("run {id} is named by a level but not open")))
}

/// How much a merge writes before it syncs that much.
const SYNC_EVERY: usize = 8 * 1024 * 1024;

/// What putting one key into the bloom filter counts for, in bytes of entries
/// merged: it takes about as long.
const BLOOM_KEY_WORK: usize = 64;

/// A merge that is done a piece at a time.
///
/// The inputs are read and the output is written page by page: what is held in
/// memory is one page of each run, one of the output, and the output's index and
/// bloom filter with 16 bytes for each input entry to build it from.
///
/// Nothing of the tree is changed, whether this succeeds or fails; dropping it at
/// any point leaves the inputs as they were. It can leave files of the new run,
/// which the caller deletes. The consumed runs' files are NOT deleted: the caller
/// must save a manifest that no longer names them (and fsync it) first, then
/// delete them with [`Run::delete_files`].
pub struct OngoingMerge {
    pub plan: MergePlan,
    /// The id of the merged run.
    pub new_id: u64,
    pub input_entries: usize,
    pub input_pages: usize,
    /// The time spent on it so far.
    pub took: Duration,
    stage: Stage,
    at_most: usize,
    options: MergeOptions,
}

/// Where and how a merge writes its run.
#[derive(Clone)]
pub struct MergeOptions {
    pub dir: PathBuf,
    pub page_size: usize,
    pub bloom_bits_per_key: usize,
    pub fsync: bool,
}

enum Stage {
    /// Entries are left. The writer is there once an entry is.
    Entries(Box<Merge<RunStream>>, Option<RunWriter>),
    /// The bloom filter is being filled.
    Bloom(RunWriter),
    /// The run is written, or there was nothing to write.
    Written(Option<Run>),
    /// An error ended it.
    Failed,
}

impl OngoingMerge {
    pub fn start(
        plan: MergePlan,
        runs: &HashMap<u64, Arc<Run>>,
        new_id: u64,
        options: MergeOptions,
    ) -> Result<Self> {
        let inputs = plan
            .consumed
            .iter()
            .map(|&id| run_of(runs, id))
            .collect::<Result<Vec<_>>>()?;
        // Duplicate keys and dropped tombstones only make it fewer.
        let at_most = inputs.iter().map(|run| run.entry_count).sum();
        let streams = inputs
            .iter()
            .map(|run| run.stream())
            .collect::<Result<Vec<_>>>()?;
        let merge = Merge::new(streams, plan.drop_tombstones)?;
        Ok(OngoingMerge {
            new_id,
            input_entries: at_most,
            input_pages: inputs.iter().map(|run| run.page_count).sum(),
            took: Duration::ZERO,
            stage: Stage::Entries(Box::new(merge), None),
            at_most,
            options,
            plan,
        })
    }

    /// Whether the run is written. It is not synced yet.
    pub fn is_written(&self) -> bool {
        matches!(self.stage, Stage::Written(_))
    }

    /// The written run, `None` when no entry was left.
    pub fn into_run(self) -> Option<Run> {
        match self.stage {
            Stage::Written(run) => run,
            _ => None,
        }
    }

    /// Go on until `work` is used up or the run is written. `work` is counted in
    /// bytes of entries taken from the inputs; it is exceeded by one entry, or by
    /// one sync of [`SYNC_EVERY`] bytes. Writing the index and the bloom filter is
    /// not divided: about a hundredth of the run's size, with a call of its own.
    ///
    /// After an error this merge is over.
    pub fn step(&mut self, work: &mut usize) -> Result<()> {
        let had = *work;
        while *work > 0 {
            self.stage = match std::mem::replace(&mut self.stage, Stage::Failed) {
                Stage::Entries(mut merge, mut writer) => {
                    if self.merge_entries(&mut merge, &mut writer, work)? {
                        match writer {
                            Some(writer) => Stage::Bloom(writer),
                            None => Stage::Written(None),
                        }
                    } else {
                        Stage::Entries(merge, writer)
                    }
                }
                Stage::Bloom(mut writer) => {
                    let keys = writer.fill_bloom(work.div_ceil(BLOOM_KEY_WORK));
                    *work = work.saturating_sub(keys * BLOOM_KEY_WORK);
                    if keys > 0 {
                        Stage::Bloom(writer)
                    } else if *work < had && self.bytes_of_others() > *work {
                        // All at once, so not on top of other work.
                        *work = 0;
                        Stage::Bloom(writer)
                    } else {
                        *work = work.saturating_sub(self.bytes_of_others());
                        Stage::Written(Some(writer.finish()?))
                    }
                }
                written @ Stage::Written(_) => {
                    self.stage = written;
                    return Ok(());
                }
                Stage::Failed => {
                    return Err(Error::Manifest("a merge that failed goes on".to_string()))
                }
            };
        }
        Ok(())
    }

    /// The size of the bloom filter's file, about, and a page for the index.
    fn bytes_of_others(&self) -> usize {
        self.at_most * self.options.bloom_bits_per_key / 8 + self.options.page_size
    }

    /// Returns whether the last entry was taken.
    fn merge_entries(
        &self,
        merge: &mut Merge<RunStream>,
        writer: &mut Option<RunWriter>,
        work: &mut usize,
    ) -> Result<bool> {
        while *work > 0 {
            let size = match merge.take().transpose()? {
                None => return Ok(true),
                Some(Merged::Dropped(size)) => size,
                Some(Merged::Kept(entry)) => {
                    let size = Page::entry_size(&entry.0, &entry.1);
                    if writer.is_none() {
                        *writer = Some(RunWriter::create(
                            &self.options.dir,
                            self.new_id,
                            self.at_most,
                            self.options.page_size,
                            self.options.bloom_bits_per_key,
                        )?);
                    }
                    if let Some(writer) = writer {
                        writer.push(entry)?;
                        if self.options.fsync && writer.unsynced() >= SYNC_EVERY {
                            writer.sync_written()?;
                        }
                    }
                    size
                }
            };
            *work = work.saturating_sub(size);
        }
        Ok(false)
    }
}

/// Whether no run outside the merge is older than one inside it, so that a
/// tombstone of the merge hides nothing any more and can be dropped.
///
/// `levels` are the levels the merge finds, and `consumed` are the runs of `source`
/// and of the levels below it that are merged. The levels above `source` and the
/// memtable are newer, and so is every run that is flushed before the merge ends. A
/// snapshot is no part of this: it names runs of its own, a restore replaces all runs
/// of the tree by them, and a read view keeps the runs it was taken with.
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
    use std::path::Path;

    struct CompactParams<'a> {
        active_dir: &'a Path,
        levels: &'a [Level],
        runs: &'a HashMap<u64, Arc<Run>>,
        new_id: u64,
        page_size: usize,
        bloom_bits_per_key: usize,
        size_ratio: usize,
        /// The work of one step.
        work: usize,
    }

    struct Compaction {
        levels: Vec<Level>,
        consumed: Vec<u64>,
        new_run: Option<Run>,
        steps: usize,
    }

    /// A whole merge of `level_idx`, step by step.
    fn compact_level(params: &CompactParams<'_>, level_idx: usize) -> Result<Compaction> {
        let plan = MergePlan::new(params.levels, params.runs, level_idx, params.size_ratio)?;
        let options = MergeOptions {
            dir: params.active_dir.to_path_buf(),
            page_size: params.page_size,
            bloom_bits_per_key: params.bloom_bits_per_key,
            fsync: false,
        };
        let mut merge = OngoingMerge::start(plan, params.runs, params.new_id, options)?;
        let mut steps = 0;
        while !merge.is_written() {
            merge.step(&mut params.work.clone())?;
            steps += 1;
        }
        let consumed = merge.plan.consumed.clone();
        let plan = |output| merge.plan.apply(params.levels, output);
        let (with, without) = (plan(Some(params.new_id)), plan(None));
        let new_run = merge.into_run();
        Ok(Compaction {
            levels: if new_run.is_some() { with } else { without },
            consumed,
            new_run,
            steps,
        })
    }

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
            work: 1,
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
            work: usize::MAX,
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

    fn files(dir: &Path, id: u64) -> [Vec<u8>; 4] {
        crate::run::run_file_paths(dir, id).map(|path| fs::read(path).unwrap())
    }

    proptest! {
        /// The run of a compaction is, byte for byte in all its files, the one
        /// that comes of reading the inputs whole, merging them in memory with
        /// `merge_entries` and writing the result, as compactions did before, however
        /// many steps it is done in.
        #[test]
        fn a_streamed_merge_writes_the_files_of_a_merge_in_memory(
            source in prop::collection::vec(arb_run(), 1..5),
            target in prop::option::of(arb_run()),
            // A run below the target, which then is not the last level: it is
            // not merged and the tombstones stay.
            below in any::<bool>(),
            work in prop_oneof![1..3000usize, Just(usize::MAX)],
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
                work,
            };
            let done = compact_level(&params, 0).unwrap();
            if work == usize::MAX {
                prop_assert_eq!(done.steps, 1);
            }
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
