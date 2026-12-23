//! Copies of refused blocks, for the operator who asks for them with
//! `DUGITE_DECODE_FAIL_DUMP=<folder>`.
//!
//! The bytes come from a peer, so what they can use of the disk is limited: a folder
//! takes [`MAX_DUMPS`] files of each [`Refused`] kind, also those of earlier runs, and
//! none is larger than [`MAX_DUMP_BYTES`]. With the one file being written that is
//! `(2 * 16 + 1) * 2.5 MB`, 82.5 MB. A full folder takes no new block until the operator
//! empties it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use dugite_primitives::hash::Hash32;
use tracing::warn;

/// Files of one kind in the folder.
pub(crate) const MAX_DUMPS: usize = 16;

/// The BlockFetch limit of one message, which no block from a peer can exceed.
pub(crate) const MAX_DUMP_BYTES: usize =
    dugite_network::protocol::blockfetch::client::MAX_MSG_BLOCK_BYTES;

/// The file being written. There is one, so what a crash leaves is overwritten.
const UNFINISHED: &str = "unfinished_dump.tmp";

/// Why the block was refused. Each kind has places of its own, so a peer that sends
/// undecodable blocks does not use up those for the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// It cannot be decoded. The file is named after the hash of its bytes.
    Undecodable,
    /// Its body is not the one its header names. The file is named after the block hash.
    BodyMismatch,
}

impl Refused {
    fn prefix(self) -> &'static str {
        match self {
            Refused::Undecodable => "decode_fail_",
            Refused::BodyMismatch => "body_mismatch_",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum NotDumped {
    #[error("it has {0} bytes, more than a block can have")]
    TooLarge(usize),
    #[error("the folder has it already")]
    Known,
    #[error("the folder has {MAX_DUMPS} blocks of this kind, which is the limit")]
    Full,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// A dump is being written.
static BUSY: AtomicBool = AtomicBool::new(false);

/// While a test sets this, a dump that has begun does not go on.
#[cfg(test)]
pub(super) static DISK_HANGS: AtomicBool = AtomicBool::new(false);

/// Whether `said` is asked for the first time. A peer can cause any of these lines with
/// every block it sends, so each is logged once per run.
fn first(said: &AtomicBool) -> bool {
    !said.swap(true, Ordering::Relaxed)
}

struct NotBusy;

impl Drop for NotBusy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

/// Keep `raw` if the operator asked for it. The node does not wait for the disk and does
/// not depend on it: a thread of its own writes the file. There is one such thread at a
/// time, for both kinds, and a block that is refused meanwhile is not kept. So a disk that
/// hangs costs one thread and the memory of one block.
pub(crate) fn dump_if_requested(kind: Refused, hash: Hash32, raw: &[u8]) {
    let Some(dir) = std::env::var_os("DUGITE_DECODE_FAIL_DUMP").map(PathBuf::from) else {
        return;
    };
    if BUSY.swap(true, Ordering::Acquire) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if first(&SAID) {
            warn!(
                ?kind,
                "refused block not dumped: another dump is being written. This is not \
                 logged again"
            );
        }
        return;
    }
    let done = NotBusy;
    let raw = raw.to_vec();
    let write = move || {
        let _done = done;
        #[cfg(test)]
        while DISK_HANGS.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        report(kind, raw.len(), &dump(&dir, kind, &hash, &raw));
    };
    if let Err(error) = std::thread::Builder::new()
        .name("failure-dump".into())
        .spawn(write)
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if first(&SAID) {
            warn!(%error, "refused block not dumped: no thread. This is not logged again");
        }
    }
}

pub(super) fn report(kind: Refused, bytes: usize, result: &Result<PathBuf, NotDumped>) {
    static FULL_SAID: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
    static FAILED_SAID: AtomicBool = AtomicBool::new(false);
    match result {
        Ok(path) => warn!(?kind, path = %path.display(), bytes, "refused block dumped"),
        Err(NotDumped::Full) => {
            if first(&FULL_SAID[kind as usize]) {
                warn!(
                    ?kind,
                    limit = MAX_DUMPS,
                    "refused block not dumped: the dump folder is full. No further block of \
                     this kind is dumped until files are removed from it, and this is not \
                     logged again"
                );
            }
        }
        Err(NotDumped::Known) => {}
        Err(reason) => {
            if first(&FAILED_SAID) {
                warn!(?kind, %reason, "refused block not dumped. This is not logged again");
            }
        }
    }
}

/// Write one dump. The same `hash` again takes no further place: an undecodable block is
/// named after its bytes, so its file is right already, and a block with a wrong body
/// replaces the one before. A file gets its name when it is whole, so a full disk leaves
/// no half dump that takes a place.
pub(crate) fn dump(
    dir: &Path,
    kind: Refused,
    hash: &Hash32,
    raw: &[u8],
) -> Result<PathBuf, NotDumped> {
    if raw.len() > MAX_DUMP_BYTES {
        return Err(NotDumped::TooLarge(raw.len()));
    }
    std::fs::create_dir_all(dir)?;
    let name = format!("{}{}.cbor", kind.prefix(), hash.to_hex());
    let path = dir.join(&name);
    if kind == Refused::Undecodable
        && std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_file())
    {
        return Err(NotDumped::Known);
    }
    let mut others = 0;
    for entry in std::fs::read_dir(dir)? {
        let found = entry?.file_name();
        let found = found.to_string_lossy();
        if found.starts_with(kind.prefix()) && found != name {
            others += 1;
            if others == MAX_DUMPS {
                return Err(NotDumped::Full);
            }
        }
    }

    // Neither step follows a symbolic link that is in the folder: `create_new` opens
    // only a file it has made, and a rename replaces the link itself.
    let unfinished = dir.join(UNFINISHED);
    match std::fs::remove_file(&unfinished) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&unfinished)?;
    let written = file
        .write_all(raw)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&unfinished, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&unfinished);
        return Err(e.into());
    }
    Ok(path)
}

/// Wait until the dump that was asked for is written or given up.
#[cfg(test)]
pub(crate) fn wait_until_idle() {
    while BUSY.load(Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
