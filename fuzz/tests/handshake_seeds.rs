//! What `fuzz_handshake` checks, on its seeds.

use dugite_fuzz::handshake::check_handshake;

#[test]
fn the_seeds_pass() {
    let seeds = concat!(env!("CARGO_MANIFEST_DIR"), "/seeds/handshake");
    let mut count = 0;
    for seed in std::fs::read_dir(seeds).unwrap() {
        check_handshake(&std::fs::read(seed.unwrap().path()).unwrap());
        count += 1;
    }
    assert!(count >= 17, "{count} seeds");
}
