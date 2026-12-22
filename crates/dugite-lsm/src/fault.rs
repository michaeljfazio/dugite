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
    /// fsync of a new run's files.
    RunSync,
    /// Reading a run that a compaction merges.
    CompactionRead,
    /// Writing the new manifest under its temporary name.
    ManifestWrite,
    /// Renaming the new manifest into place.
    ManifestRename,
    /// fsync of the store directory after the rename.
    ManifestDirSync,
    /// Appending to the WAL: half of the bytes are written, then it fails.
    WalAppend,
    /// Cutting a half-written WAL entry off again.
    WalTruncate,
    /// Deleting a WAL segment.
    WalDelete,
    /// Creating a WAL segment.
    WalOpen,
    /// Linking a run's file into a snapshot, or into `active/` for a restore.
    SnapshotLink,
    /// Writing a snapshot's metadata.
    SnapshotMeta,
    /// Renaming a finished snapshot into place.
    SnapshotRename,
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

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn point(_step: Step) -> std::io::Result<()> {
    Ok(())
}
