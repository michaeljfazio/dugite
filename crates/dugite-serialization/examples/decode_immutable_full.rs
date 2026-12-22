//! Decode every block of an ImmutableDB with the FULL decoder and count the results per era.
//!
//! An apply-only replay uses the minimal decoder, which skips witness sets, so it cannot show
//! that no real block is refused by a witness-set rule. This reads each block's bytes from the
//! chunk files (never writing) and runs [`decode_block`] on them. It also counts the witness
//! sets that hold an empty field, by era and key.
//!
//! ```text
//! cargo run --release -p dugite-serialization --example decode_immutable_full -- <immutable-dir>
//! ```
//!
//! Exits 1 if any block is refused, 2 if the directory holds no chunk.

use dugite_serialization::decode_block;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const SECONDARY_ENTRY_SIZE: usize = 56;

#[derive(Default)]
struct Totals {
    /// Era name: blocks, transactions.
    eras: BTreeMap<String, (u64, u64)>,
    /// (era name, witness-set key): empty fields.
    empty_fields: BTreeMap<(String, u64), u64>,
    refused: Vec<String>,
}

/// The keys of witness set `raw` whose value is an empty list, tagged or not, or an empty map.
fn empty_keys(raw: &[u8]) -> Result<Vec<u64>, minicbor::decode::Error> {
    let mut d = minicbor::Decoder::new(raw);
    let len = d.map()?;
    let mut keys = Vec::new();
    let mut read = 0;
    while len.map_or(raw.get(d.position()) != Some(&0xff), |n| read < n) {
        let key = d.u64()?;
        let start = d.position();
        d.skip()?;
        let value = &raw[start..d.position()];
        let value = value.strip_prefix(&[0xd9, 0x01, 0x02]).unwrap_or(value);
        if matches!(value, [0x80] | [0x9f, 0xff] | [0xa0] | [0xbf, 0xff]) {
            keys.push(key);
        }
        read += 1;
    }
    Ok(keys)
}

fn scan(chunk: &Path, totals: &mut Totals) {
    let data = std::fs::read(chunk).expect("chunk file");
    let secondary = std::fs::read(chunk.with_extension("secondary")).expect("secondary index");
    assert_eq!(secondary.len() % SECONDARY_ENTRY_SIZE, 0, "{chunk:?}");
    let mut offsets: Vec<usize> = secondary
        .chunks_exact(SECONDARY_ENTRY_SIZE)
        .map(|e| u64::from_be_bytes(e[..8].try_into().expect("8 bytes")) as usize)
        .collect();
    offsets.push(data.len());
    for w in offsets.windows(2) {
        let bytes = &data[w[0]..w[1]];
        let block = match decode_block(bytes) {
            Ok(block) => block,
            Err(e) => {
                totals
                    .refused
                    .push(format!("{} offset {}: {e}", chunk.display(), w[0]));
                continue;
            }
        };
        let era = format!("{:?}", block.era);
        let count = totals.eras.entry(era.clone()).or_default();
        count.0 += 1;
        count.1 += block.transactions.len() as u64;
        if block.era == dugite_primitives::era::Era::Byron {
            continue;
        }
        for tx in &block.transactions {
            let raw = tx.raw_witness_cbor.as_ref().expect("witness bytes");
            for key in empty_keys(raw).expect("a decoded witness set is well-formed") {
                *totals.empty_fields.entry((era.clone(), key)).or_default() += 1;
            }
        }
    }
}

fn main() {
    let dir = PathBuf::from(std::env::args_os().nth(1).expect("usage: <immutable-dir>"));
    let mut chunks: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("readable directory")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "chunk"))
        .collect();
    chunks.sort();
    if chunks.is_empty() {
        eprintln!("no chunk in {}", dir.display());
        std::process::exit(2);
    }

    let next = AtomicUsize::new(0);
    let all = Mutex::new(Totals::default());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut mine = Totals::default();
                while let Some(chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    scan(chunk, &mut mine);
                }
                let mut all = all.lock().expect("no panic while held");
                for (era, (blocks, txs)) in mine.eras {
                    let count = all.eras.entry(era).or_default();
                    count.0 += blocks;
                    count.1 += txs;
                }
                for (field, n) in mine.empty_fields {
                    *all.empty_fields.entry(field).or_default() += n;
                }
                all.refused.extend(mine.refused);
            });
        }
    });

    let all = all.into_inner().expect("no worker panicked");
    println!("{} chunks", chunks.len());
    for (era, (blocks, txs)) in &all.eras {
        println!("{era}: {blocks} blocks, {txs} transactions decoded");
    }
    for ((era, key), n) in &all.empty_fields {
        println!("{era}: {n} witness sets with an empty key {key}");
    }
    println!("refused: {}", all.refused.len());
    for r in all.refused.iter().take(20) {
        println!("  {r}");
    }
    if !all.refused.is_empty() {
        std::process::exit(1);
    }
}
