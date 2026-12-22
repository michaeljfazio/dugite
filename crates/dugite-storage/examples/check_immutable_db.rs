//! Check every block of an ImmutableDB, as the node does at startup after an
//! unclean stop. Reads only.
//!
//! ```sh
//! cargo run --release -p dugite-storage --example check_immutable_db -- <db>/immutable [slots-per-chunk]
//! ```

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().init();
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .ok_or("usage: check_immutable_db <dir> [slots-per-chunk]")?;
    let chunk_size = args.next().map_or(Ok(21_600), |s| s.parse())?;
    let found = dugite_storage::immutable_validation::validate(
        std::path::Path::new(&dir),
        chunk_size,
        dugite_storage::immutable_validation::shelley_body_check,
    )?;
    println!(
        "blocks={} bytes={} undecoded={} intact={} cut={:?} elapsed={:.2?}",
        found.blocks,
        found.bytes,
        found.undecoded,
        found.is_intact(),
        found.cut,
        found.elapsed
    );
    Ok(())
}
