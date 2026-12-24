//! The mark of a Mithril import that is not done.
//!
//! An import replaces a database in stages: the blocks, the ledger state, the ledger
//! snapshots, the UTxO store. The mark is on the disk before the first of them and goes after
//! the last, so an import that was killed in between is told from a whole database. Missing
//! blocks do not tell it, and neither does a missing `immutable/clean`: a node that was killed
//! leaves none either.
//!
//! A database without the mark is whole as far as an import goes, also one that was made
//! before there was a mark.

use std::fs;
use std::io;
use std::path::Path;

use crate::immutable_db::sync_dir;

/// The file in the database directory. Its content is for a human who finds it; an empty one,
/// as a power cut can leave it, counts too.
pub const UNFINISHED_IMPORT: &str = "mithril-import-unfinished";

/// Whether an import into `db_path` began to replace the database and did not end.
pub fn is_unfinished(db_path: &Path) -> io::Result<bool> {
    db_path.join(UNFINISHED_IMPORT).try_exists()
}

/// Mark the database as not whole. Durable on return.
pub fn begin(db_path: &Path) -> io::Result<()> {
    use io::Write;
    let mut file = fs::File::create(db_path.join(UNFINISHED_IMPORT))?;
    file.write_all(
        b"A Mithril import is replacing this database, or was interrupted while it did.\n\
          Do not delete this file: run `dugite-node mithril-import` again.\n",
    )?;
    file.sync_all()?;
    sync_dir(db_path)
}

/// Take the mark away. What is in `folders` is made durable first, and so are the deletions in
/// `db_path`: after a power cut the mark must not be gone while an imported file is.
pub fn finish(db_path: &Path, folders: &[&Path]) -> io::Result<()> {
    for folder in folders {
        sync_tree(folder)?;
    }
    sync_dir(db_path)?;
    fs::remove_file(db_path.join(UNFINISHED_IMPORT))?;
    sync_dir(db_path)
}

/// A folder that does not exist has nothing to write.
fn sync_tree(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            sync_tree(&path)?;
        } else {
            fs::File::open(&path)?.sync_all()?;
        }
    }
    sync_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_stands_from_begin_to_finish() {
        let db = tempfile::tempdir().unwrap();
        assert!(!is_unfinished(db.path()).unwrap());
        begin(db.path()).unwrap();
        assert!(is_unfinished(db.path()).unwrap());
        begin(db.path()).expect("an import after an interrupted one");

        let folder = db.path().join("haskell-ledger");
        fs::create_dir_all(folder.join("10/tables")).unwrap();
        fs::write(folder.join("10/tables/tvar"), b"data").unwrap();
        finish(db.path(), &[&folder, &db.path().join("missing")]).unwrap();
        assert!(!is_unfinished(db.path()).unwrap());
    }

    /// A power cut can leave the file without its content.
    #[test]
    fn an_empty_mark_counts() {
        let db = tempfile::tempdir().unwrap();
        fs::write(db.path().join(UNFINISHED_IMPORT), b"").unwrap();
        assert!(is_unfinished(db.path()).unwrap());
    }

    /// The database must not pass for a whole one if its files may not be on the disk.
    #[cfg(unix)]
    #[test]
    fn the_mark_stays_if_a_file_cannot_be_made_durable() {
        let db = tempfile::tempdir().unwrap();
        begin(db.path()).unwrap();
        let folder = db.path().join("immutable");
        fs::create_dir(&folder).unwrap();
        // It names no file, so it cannot be opened, also not by root.
        std::os::unix::fs::symlink("nowhere", folder.join("00000.chunk")).unwrap();
        finish(db.path(), &[&folder]).unwrap_err();
        assert!(is_unfinished(db.path()).unwrap());
    }
}
