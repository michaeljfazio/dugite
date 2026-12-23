//! Node modules compiled directly into the fuzz crate.
//!
//! See `n2c_query` for why the `dugite-node` crate is not a dependency.

pub mod n2c_query;

/// `types.rs` names one type of dugite-node's `node/query.rs`, for a field of
/// `NodeStateSnapshot`. No target builds such a state; the reply encoder takes the
/// computed `PossibleRewardUpdateSnapshot`.
pub mod query {
    #[derive(Clone, Debug, Default)]
    pub struct LazyRewardUpdate;
}
