//! Failure injection for this crate's tests. In a normal build every call here
//! is an empty function.

/// A place where the file system can refuse an operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step {
    /// Creating a run's data file.
    RunData,
    /// Creating a run's bloom filter file, after its data file.
    RunBloom,
    /// Creating a run's index file, after the other two.
    RunIndex,
    /// Creating a run's checksums file, last.
    RunChecksums,
    /// fsync of a new run's files.
    RunSync,
    /// Reading a run that a compaction merges.
    CompactionRead,
    /// fsync of what a merge has written so far.
    MergeSync,
    /// Writing the new manifest under its temporary name.
    ManifestWrite,
    /// Renaming the new manifest into place.
    ManifestRename,
    /// fsync of the store directory after the rename.
    ManifestDirSync,
    /// Linking a run's file into a snapshot, or into `active/` for a restore.
    SnapshotLink,
    /// Writing a snapshot's metadata.
    SnapshotMeta,
    /// fsync of a finished snapshot's files, before its rename.
    SnapshotSync,
    /// Renaming a finished snapshot into place.
    SnapshotRename,
    /// fsync of the directory of the snapshots after the rename.
    SnapshotDirSync,
    /// Opening a restored run.
    RestoreOpen,
}

/// An armed step.
#[cfg(test)]
struct Armed {
    step: Step,
    /// How many passes it still lets through.
    skip: usize,
    /// How often it has failed.
    fired: usize,
}

#[cfg(test)]
thread_local! {
    static ARMED: std::cell::RefCell<Vec<Armed>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Fail every pass through `step` on this thread after the first `skip`, as a
/// full disk does, until [`disarm`]. Several steps can be armed at once.
#[cfg(test)]
pub(crate) fn arm(step: Step, skip: usize) {
    let fired = 0;
    ARMED.with(|a| a.borrow_mut().push(Armed { step, skip, fired }));
}

/// Stop failing, and return how often the armed steps failed.
#[cfg(test)]
pub(crate) fn disarm() -> usize {
    ARMED.with(|a| a.borrow_mut().drain(..).map(|a| a.fired).sum())
}

/// Fail with "no space left on device" when a test armed `step`.
#[cfg(test)]
pub(crate) fn point(step: Step) -> std::io::Result<()> {
    ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        let Some(a) = armed.iter_mut().find(|a| a.step == step) else {
            return Ok(());
        };
        if a.skip > 0 {
            a.skip -= 1;
            return Ok(());
        }
        a.fired += 1;
        Err(std::io::Error::from_raw_os_error(28))
    })
}

#[cfg(test)]
thread_local! {
    static DIR_SYNCS: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// From now on every sync of a directory fails on this thread with this error code.
#[cfg(test)]
pub(crate) fn fail_dir_syncs(code: Option<i32>) {
    DIR_SYNCS.set(code);
}

#[cfg(test)]
pub(crate) fn dir_sync_error() -> Option<std::io::Error> {
    DIR_SYNCS.get().map(std::io::Error::from_raw_os_error)
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn point(_step: Step) -> std::io::Result<()> {
    Ok(())
}
