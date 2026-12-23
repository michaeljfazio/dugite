//! In a file of its own because the fuzz crate compiles it in, for the query encoder.

/// How many of the first pools are big, see `accumulate_big_ledger_stake`.
/// `stakes` are in the same order.
pub fn big_ledger_pool_count(stakes: impl Iterator<Item = u64> + Clone) -> usize {
    let total: u128 = stakes.clone().map(u128::from).sum();
    let mut before: u128 = 0;
    stakes
        .take_while(|&stake| {
            let big = before * 10 <= total * 9;
            before += u128::from(stake);
            big
        })
        .count()
}
