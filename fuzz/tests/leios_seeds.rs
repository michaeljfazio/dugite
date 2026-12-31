//! What the `fuzz_leios_*` targets check, on their seeds: none stops at the first decoder.

use dugite_fuzz::leios::{self, Reached};

fn whole(target: &str, count: usize, check: fn(&[u8]) -> Reached) {
    let seeds = format!("{}/seeds/{target}", env!("CARGO_MANIFEST_DIR"));
    let mut found = 0;
    for seed in std::fs::read_dir(seeds).unwrap() {
        let path = seed.unwrap().path();
        let reached = check(&std::fs::read(&path).unwrap());
        assert_eq!(reached, Reached::Whole, "{}", path.display());
        found += 1;
    }
    assert!(found >= count, "{found} seeds of {target}");
}

#[test]
fn the_seeds_are_read_to_the_end() {
    whole("leios_notify_msg", 9, leios::check_notify);
    whole("leios_fetch_msg", 7, leios::check_fetch);
    whole("leios_vote", 3, leios::check_vote);
    whole("leios_certificate", 3, leios::check_certificate);
    whole("leios_endorser_block", 4, leios::check_endorser_block);
}
