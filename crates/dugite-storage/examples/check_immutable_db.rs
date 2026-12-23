//! Check every block of an ImmutableDB, as the node does at startup after an
//! unclean stop. Reads only.
//!
//! ```sh
//! cargo run --release -p dugite-storage --example check_immutable_db -- <db>/immutable [slots-per-chunk]
//! ```
//!
//! The directory may hold any run of chunks of a chain. `indexes_that_differ` is the
//! number of chunks whose `.secondary` index an unclean start would write again: 0
//! says that dugite and the node that wrote them agree on every entry.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().init();
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .ok_or("usage: check_immutable_db <dir> [slots-per-chunk]")?;
    let chunk_size = args.next().map_or(Ok(21_600), |s| s.parse())?;
    let found = dugite_storage::immutable_validation::validate_excerpt(
        std::path::Path::new(&dir),
        chunk_size,
        dugite_storage::immutable_validation::shelley_body_check,
    )?;
    println!("{found:#?}");
    Ok(())
}
