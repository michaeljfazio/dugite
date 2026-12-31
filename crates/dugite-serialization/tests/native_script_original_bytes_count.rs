//! Counts, over real transactions, the native script witnesses whose original bytes
//! cannot be cut out of the raw witness set.
//!
//! The ledger refuses a transaction from the wire if
//! `witness_native_script_original_bytes` does not give one span for each script that the
//! decoder read (`witness_native_original_bytes` in dugite-ledger). So a witness set that
//! the decoder takes and the cutter does not would stop the node at a valid block. This test
//! puts the same question to stored blocks and to the cardano-cbor-dataset:
//!
//! ```text
//! DUGITE_IMMUTABLE_DIRS=<dir>[:<dir>...] DUGITE_CBOR_DATASET=<corpora>/cbor-dataset/dataset \
//!     cargo nextest run --release -p dugite-serialization \
//!     --test native_script_original_bytes_count --run-ignored only --no-capture
//! ```
//!
//! The directories are searched for `NNNNN.chunk` files, each with its `.secondary` index.
//! They are only read. An era of [`CHAIN_ERAS`], and the era of a dataset test, without a
//! single script fails the test, as nothing was measured for it. Every other era is printed
//! with what was found, or as not measured on that data.
//!
//! A stored transaction goes through both decoders: the block's, and alone, as a peer or a
//! client sends it. Allegra is not in [`CHAIN_ERAS`]: the 71,965
//! Allegra transactions of the pieces that this was written for have no native script.
//! In its place every Mary witness set with a native script goes, in a body made up for it,
//! through Allegra's and Shelley's decoder. Each must decode to the scripts that Mary's decoder
//! reads; only Shelley must refuse, and refuse all, that have a time lock, which it has not.
//!
//! Not asked here: the ledger also refuses a sub-transaction with scripts and no raw witness
//! set. That rests on the decoder, which always keeps it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use dugite_primitives::era::Era;
use dugite_primitives::transaction::{NativeScript, Transaction};
use dugite_serialization::{
    decode_block, decode_transaction, decode_transaction_for_era, encode_native_script,
    witness_native_script_original_bytes,
};

/// The eras whose scripts the stored blocks must show.
const CHAIN_ERAS: [Era; 4] = [Era::Mary, Era::Alonzo, Era::Babbage, Era::Conway];
const ALL_ERAS: [Era; 8] = [
    Era::Byron,
    Era::Shelley,
    Era::Allegra,
    Era::Mary,
    Era::Alonzo,
    Era::Babbage,
    Era::Conway,
    Era::Dijkstra,
];

#[derive(Default, Clone, Copy)]
struct Counts {
    transactions: u64,
    sub_transactions: u64,
    /// Witness sets, of transactions and sub-transactions, with native scripts.
    with_scripts: u64,
    cut: u64,
    /// Of `cut`: scripts whose bytes are not what we would write.
    not_our_encoding: u64,
    /// Witness sets that the ledger would refuse.
    misses: u64,
}

impl Counts {
    fn add(&mut self, other: &Counts) {
        self.transactions += other.transactions;
        self.sub_transactions += other.sub_transactions;
        self.with_scripts += other.with_scripts;
        self.cut += other.cut;
        self.not_our_encoding += other.not_our_encoding;
        self.misses += other.misses;
    }
}

#[derive(Default)]
struct Tally {
    by_era: BTreeMap<String, Counts>,
    /// Of `by_era`'s Dijkstra: the witness sets of sub-transactions.
    of_sub_transactions: Counts,
    missed: Vec<String>,
}

/// Whose witness set it is.
#[derive(Clone, Copy, PartialEq)]
enum Of {
    Transaction,
    SubTransaction,
}

impl Tally {
    fn witness_set(
        &mut self,
        of: Of,
        era: Era,
        scripts: &[NativeScript],
        raw: Option<&[u8]>,
        at: &str,
    ) {
        if scripts.is_empty() {
            return;
        }
        let spans = raw.and_then(|raw| witness_native_script_original_bytes(raw, era));
        let mut one = Counts::default();
        let counts = &mut one;
        counts.with_scripts += 1;
        match spans {
            Some(spans) if spans.len() == scripts.len() => {
                counts.cut += spans.len() as u64;
                counts.not_our_encoding += spans
                    .iter()
                    .zip(scripts)
                    .filter(|(span, script)| **span != encode_native_script(script))
                    .count() as u64;
            }
            other => {
                counts.misses += 1;
                self.missed.push(format!(
                    "{era:?}, {at}: {} scripts read, {:?} cut",
                    scripts.len(),
                    other.map(|spans| spans.len())
                ));
            }
        }
        self.by_era.entry(format!("{era:?}")).or_default().add(&one);
        if of == Of::SubTransaction {
            self.of_sub_transactions.add(&one);
        }
    }

    fn transaction(&mut self, tx: &Transaction, at: &str) {
        let counts = self.by_era.entry(format!("{:?}", tx.era)).or_default();
        counts.transactions += 1;
        counts.sub_transactions += tx.body.sub_transactions.len() as u64;
        let at = format!("{at}, transaction {}", tx.hash.to_hex());
        self.witness_set(
            Of::Transaction,
            tx.era,
            &tx.witness_set.native_scripts,
            tx.raw_witness_cbor.as_deref(),
            &at,
        );
        for sub in &tx.body.sub_transactions {
            self.witness_set(
                Of::SubTransaction,
                Era::Dijkstra,
                &sub.witness_set.native_scripts,
                sub.raw_witness_cbor.as_deref(),
                &format!("{at}, sub-transaction {}", sub.tx_id.to_hex()),
            );
        }
    }

    fn add(&mut self, other: Tally) {
        for (era, c) in other.by_era {
            self.by_era.entry(era).or_default().add(&c);
        }
        self.of_sub_transactions.add(&other.of_sub_transactions);
        self.missed.extend(other.missed);
    }

    /// Print a line for every era. Returns what is wrong: the misses, and the claimed eras
    /// without scripts.
    fn judge(&self, source: &str, claimed: &[Era]) -> Vec<String> {
        for era in ALL_ERAS {
            let c = self
                .by_era
                .get(&format!("{era:?}"))
                .copied()
                .unwrap_or_default();
            println!(
                "{source}, {era:?}: {} transactions, {} sub-transactions, {} witness sets with \
                 native scripts, {} scripts cut ({} not in our encoding), {} misses{}",
                c.transactions,
                c.sub_transactions,
                c.with_scripts,
                c.cut,
                c.not_our_encoding,
                c.misses,
                if c.with_scripts == 0 {
                    ": NOT MEASURED on this data"
                } else {
                    ""
                }
            );
        }
        let subs = &self.of_sub_transactions;
        println!(
            "{source}, sub-transactions, in Dijkstra's line too: {} witness sets with native \
             scripts, {} scripts cut ({} not in our encoding), {} misses{}",
            subs.with_scripts,
            subs.cut,
            subs.not_our_encoding,
            subs.misses,
            if subs.with_scripts == 0 {
                ": NOT MEASURED on this data"
            } else {
                ""
            }
        );
        let mut wrong = Vec::new();
        if !self.missed.is_empty() {
            wrong.push(format!(
                "{source}: {} witness sets that the ledger would refuse, the first:\n{}",
                self.missed.len(),
                first(&self.missed)
            ));
        }
        for era in claimed {
            if self.by_era.get(&format!("{era:?}")).map_or(0, |c| c.cut) == 0 {
                wrong.push(format!("{source}: no native script of {era:?} was seen"));
            }
        }
        wrong
    }
}

fn first(lines: &[String]) -> String {
    lines
        .iter()
        .take(20)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every file below `dir` whose name ends with `suffix`, in order.
fn files(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                open.push(path);
            } else if path.to_string_lossy().ends_with(suffix) {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// What the stored blocks gave.
#[derive(Default)]
struct Stored {
    in_blocks: Tally,
    /// The transactions again, each decoded alone.
    alone: Tally,
    /// Mary's witness sets with native scripts, each in a body made up for it.
    mary_as_shelley: Tally,
    mary_as_allegra: Tally,
    /// Transactions that decode in their block, but not alone or not to the same scripts, and
    /// Mary's witness sets that an older era wrongly refuses, takes, or reads otherwise.
    not_alone: Vec<String>,
    /// Mary's witness sets with a time lock, which Shelley refuses.
    with_time_lock: u64,
    /// Transactions, by era, that the block's decoder gives no bytes for. They cannot be decoded
    /// alone.
    without_raw_bytes: BTreeMap<String, u64>,
}

impl Stored {
    fn add(&mut self, other: Stored) {
        self.in_blocks.add(other.in_blocks);
        self.alone.add(other.alone);
        self.mary_as_shelley.add(other.mary_as_shelley);
        self.mary_as_allegra.add(other.mary_as_allegra);
        self.not_alone.extend(other.not_alone);
        self.with_time_lock += other.with_time_lock;
        for (era, count) in other.without_raw_bytes {
            *self.without_raw_bytes.entry(era).or_default() += count;
        }
    }

    fn transaction(&mut self, tx: &Transaction, at: &str) {
        self.in_blocks.transaction(tx, at);
        let name = format!("{:?}, {at}, transaction {}", tx.era, tx.hash.to_hex());
        match tx.raw_cbor.as_deref() {
            None => {
                let era = format!("{:?}", tx.era);
                *self.without_raw_bytes.entry(era).or_default() += 1;
            }
            Some(raw) => match decode_transaction_for_era(tx.era, raw) {
                Ok(alone) => {
                    if alone.hash != tx.hash
                        || alone.witness_set.native_scripts != tx.witness_set.native_scripts
                    {
                        self.not_alone.push(format!("{name}: another result"));
                    }
                    self.alone.transaction(&alone, at);
                }
                Err(e) => self.not_alone.push(format!("{name}: {e}")),
            },
        }
        if tx.era == Era::Mary && !tx.witness_set.native_scripts.is_empty() {
            let Some(raw) = tx.raw_witness_cbor.as_deref() else {
                // A miss, counted above.
                return;
            };
            let time_lock = tx.witness_set.native_scripts.iter().any(has_time_lock);
            self.with_time_lock += u64::from(time_lock);
            for (era, tally) in [
                (Era::Shelley, &mut self.mary_as_shelley),
                (Era::Allegra, &mut self.mary_as_allegra),
            ] {
                let refuses = era == Era::Shelley && time_lock;
                match decode_transaction_for_era(era, &transaction_around(era, raw)) {
                    Ok(_) if refuses => {
                        self.not_alone
                            .push(format!("{name}: a time lock in {era:?}"));
                    }
                    Err(_) if refuses => {}
                    Ok(older) => {
                        assert_eq!(older.era, era, "{name}");
                        if older.witness_set.native_scripts != tx.witness_set.native_scripts {
                            self.not_alone
                                .push(format!("{name}: other scripts as {era:?}"));
                        }
                        tally.transaction(&older, at);
                    }
                    Err(e) => self.not_alone.push(format!("{name}, as {era:?}: {e}")),
                }
            }
        }
    }
}

fn has_time_lock(script: &NativeScript) -> bool {
    match script {
        NativeScript::InvalidBefore(_) | NativeScript::InvalidHereafter(_) => true,
        NativeScript::ScriptAll(scripts)
        | NativeScript::ScriptAny(scripts)
        | NativeScript::ScriptNOfK(_, scripts) => scripts.iter().any(has_time_lock),
        _ => false,
    }
}

fn chunk(path: &Path) -> Stored {
    let bytes = read(path);
    let index = read(&path.with_extension("secondary"));
    assert_eq!(index.len() % 56, 0, "{}", path.display());
    let mut offsets: Vec<usize> = index
        .chunks(56)
        .map(|entry| u64::from_be_bytes(entry[..8].try_into().unwrap()) as usize)
        .collect();
    offsets.push(bytes.len());
    let mut stored = Stored::default();
    for range in offsets.windows(2) {
        let at = format!("{} at {}", path.display(), range[0]);
        let block =
            decode_block(&bytes[range[0]..range[1]]).unwrap_or_else(|e| panic!("{at}: {e}"));
        for tx in &block.transactions {
            stored.transaction(tx, &at);
        }
    }
    stored
}

#[test]
#[ignore = "needs DUGITE_IMMUTABLE_DIRS, directories with ImmutableDB chunks"]
fn every_native_script_of_the_stored_blocks_has_its_original_bytes() {
    let dirs = std::env::var_os("DUGITE_IMMUTABLE_DIRS")
        .expect("DUGITE_IMMUTABLE_DIRS names directories with ImmutableDB chunks");
    let mut chunks = Vec::new();
    for dir in std::env::split_paths(&dirs) {
        let found = files(&dir, ".chunk");
        assert!(!found.is_empty(), "{}: no chunks", dir.display());
        println!("{}: {} chunks", dir.display(), found.len());
        chunks.extend(found);
    }
    let next = AtomicUsize::new(0);
    let total = Mutex::new(Stored::default());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut stored = Stored::default();
                while let Some(path) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    stored.add(chunk(path));
                }
                total.lock().unwrap().add(stored);
            });
        }
    });
    let total = total.into_inner().unwrap();
    let mut wrong = total.in_blocks.judge("stored blocks", &CHAIN_ERAS);
    wrong.extend(total.alone.judge("stored, decoded alone", &CHAIN_ERAS));
    wrong.extend(total.mary_as_shelley.judge("Mary's read as Shelley", &[]));
    wrong.extend(
        total
            .mary_as_allegra
            .judge("Mary's read as Allegra", &[Era::Allegra]),
    );
    let with_scripts = |tally: &Tally, era: Era| {
        let counts = tally.by_era.get(&format!("{era:?}"));
        counts.map_or(0, |counts| counts.with_scripts)
    };
    let of_mary = with_scripts(&total.in_blocks, Era::Mary);
    println!(
        "Mary's witness sets with a time lock, refused as Shelley's: {}",
        total.with_time_lock
    );
    for (tally, era, refused) in [
        (&total.mary_as_shelley, Era::Shelley, total.with_time_lock),
        (&total.mary_as_allegra, Era::Allegra, 0),
    ] {
        let read = with_scripts(tally, era);
        if read + refused != of_mary {
            wrong.push(format!(
                "{read} read and {refused} refused of Mary's {of_mary} witness sets as {era:?}"
            ));
        }
    }
    println!(
        "transactions without raw bytes, not decoded alone: {:?}",
        total.without_raw_bytes
    );
    // Byron has no native scripts. In any other era such a transaction is a gap.
    if total.without_raw_bytes.keys().any(|era| era != "Byron") {
        wrong.push(format!("without raw bytes: {:?}", total.without_raw_bytes));
    }
    println!("not the same alone: {}", total.not_alone.len());
    if !total.not_alone.is_empty() {
        wrong.push(format!("not the same alone:\n{}", first(&total.not_alone)));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A transaction of `era` with `witness_set`, no auxiliary data, and a body of one input, no
/// outputs and no fee, and before Alonzo a time to live, which Shelley needs. It has the validity
/// flag in Alonzo to Conway.
fn transaction_around(era: Era, witness_set: &[u8]) -> Vec<u8> {
    let has_flag = (Era::Alonzo..=Era::Conway).contains(&era);
    let early = era < Era::Alonzo;
    let mut tx = vec![if has_flag { 0x84 } else { 0x83 }];
    tx.push(if early { 0xa4 } else { 0xa3 });
    tx.push(0x00);
    if !early {
        tx.extend([0xd9, 0x01, 0x02]);
    }
    tx.extend([0x81, 0x82, 0x58, 0x20]);
    tx.extend([0x11; 32]);
    tx.extend([0x00, 0x01, 0x80, 0x02, 0x00]);
    if early {
        tx.extend([0x03, 0x01]);
    }
    tx.extend(witness_set);
    if has_flag {
        tx.push(0xf5);
    }
    tx.push(0xf6);
    tx
}

/// The classes of the dataset whose samples cardano-ledger decodes. The others are broken on
/// purpose.
const GOOD_CLASSES: [&str; 2] = ["valid", "manual-valid"];

/// The class of a sample: the directory below that of its rule.
fn class_of(sample: &Path, rule_dir: &Path) -> String {
    let below = sample.strip_prefix(rule_dir).expect("below its rule");
    let class = below.components().next().expect("a class");
    class.as_os_str().to_string_lossy().into_owned()
}

/// The dataset's samples are generated, many of them in unusual encodings. Every sample of the
/// [`GOOD_CLASSES`] must decode. Of the others those count that the decoder takes, also if it
/// should refuse them.
fn count_dataset(era: Era, name: &str, tx_tag: u16, block_tag: Option<u8>) {
    let root: PathBuf = std::env::var_os("DUGITE_CBOR_DATASET")
        .expect("DUGITE_CBOR_DATASET names the `dataset` directory")
        .into();
    let mut tally = Tally::default();
    let mut wrong = Vec::new();
    let rules: &[&str] = match block_tag {
        Some(_) => &["block", "transaction", "transaction_witness_set"],
        None => &["transaction", "transaction_witness_set"],
    };
    for &rule in rules {
        let dir = root.join(name).join(rule);
        // By class: taken, refused, and the first refusal.
        let mut classes: BTreeMap<String, (u64, u64, Option<String>)> = BTreeMap::new();
        for path in files(&dir, ".input.cbor") {
            let bytes = read(&path);
            let at = path.display().to_string();
            let transactions = match (rule, block_tag) {
                ("block", Some(tag)) => {
                    let enveloped = [&[0x82, tag][..], &bytes].concat();
                    decode_block(&enveloped).map(|block| block.transactions)
                }
                ("transaction", _) => decode_transaction(tx_tag, &bytes).map(|tx| vec![tx]),
                _ => {
                    decode_transaction(tx_tag, &transaction_around(era, &bytes)).map(|tx| vec![tx])
                }
            };
            let (taken, refused, first_error) = classes.entry(class_of(&path, &dir)).or_default();
            match transactions {
                Ok(transactions) => {
                    *taken += 1;
                    for tx in &transactions {
                        assert_eq!(tx.era, era, "{at}");
                        tally.transaction(tx, &at);
                    }
                }
                Err(e) => {
                    *refused += 1;
                    first_error.get_or_insert_with(|| format!("{at}: {e}"));
                }
            }
        }
        for (class, (taken, refused, first_error)) in &classes {
            println!("{name}/{rule}/{class}: {taken} accepted, {refused} refused");
            if let (true, Some(e)) = (GOOD_CLASSES.contains(&class.as_str()), first_error) {
                println!("  the first refused: {e}");
                wrong.push(format!(
                    "{name}/{rule}/{class}: {refused} refused, the first: {e}"
                ));
            }
        }
        if !GOOD_CLASSES
            .iter()
            .any(|class| classes.contains_key(*class))
        {
            wrong.push(format!("{name}/{rule}: no sample that must decode"));
        }
    }
    wrong.extend(tally.judge(&format!("dataset, {name}"), &[era]));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
#[ignore = "needs DUGITE_CBOR_DATASET, the `dataset` directory of the cardano-cbor-dataset"]
fn every_native_script_of_the_conway_dataset_has_its_original_bytes() {
    count_dataset(Era::Conway, "conway", 6, Some(7));
}

/// The dataset's Dijkstra is not that of cardano-node 12.0.1: it was made with cardano-ledger
/// `6176e413`, whose transactions 12.0.1 refuses in the main. So its good classes cannot all
/// decode here, and this test FAILS on the pinned dataset, after it has counted the scripts of
/// what does decode. What differs:
///
/// - The balance intervals (body keys 26 and 27) of all but one of its 102 good transactions are
///   keyed by a credential, an array. 12.0.1 has the bytes of an `AccountAddress`
///   (`account_balance_intervals = {+ reward_account => account_balance_interval}`,
///   `eras/dijkstra/impl/cddl/data/dijkstra.cddl:862`).
/// - The witness set `manual-valid/bootstrap-witnesses-empty` has an empty set under key 2, which
///   12.0.1 refuses (`addrWitsSetDecoder`, `Alonzo/TxWits.hs:637-648`).
/// - Its byte strings may be of indefinite length, which cardano-ledger-binary 1.10.3.0 refuses
///   (`cbor_dataset_header_path.rs` has the source).
///
/// Dijkstra transactions of 12.0.1 are counted by the test on stored blocks, if they are in its
/// directories. This one is for a dataset made with the ledger of 12.0.1 or later. Blocks are left
/// out of it, as their headers differ too.
#[test]
#[ignore = "the pinned dataset has the Dijkstra transactions of another cardano-ledger than \
            cardano-node 12.0.1's, which refuses them; for a newer one, set DUGITE_CBOR_DATASET"]
fn every_native_script_of_the_dijkstra_dataset_has_its_original_bytes() {
    count_dataset(Era::Dijkstra, "dijkstra", 7, None);
}
