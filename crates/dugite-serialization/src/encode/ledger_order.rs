//! Ledger-order views of the maps and sets the encoders emit.
//!
//! A Haskell `Map`/`Set` encodes in its key's `Ord` order. The key types the
//! ledger uses order as follows (cardano-ledger
//! `95b369053fd32422695a81fb7d5289d6dd35eee2`, cardano-node 11.2.3):
//!
//! * `Credential` (`Credential.hs:98-101`) derives `Ord` over
//!   `ScriptHashObj | KeyHashObj`, so every script credential sorts BEFORE
//!   every key credential, then by 28-byte hash.
//! * `Voter` (`Procedures.hs:351-355`) derives `Ord` over
//!   `CommitteeVoter | DRepVoter | StakePoolVoter`, each credential ordered as
//!   above. The wire tags (`0` CC key, `1` CC script, `2` DRep key, `3` DRep
//!   script, `4` pool) therefore do NOT ascend on the wire.
//! * `AccountAddress` (`Address.hs:183-187`) derives `Ord` over
//!   `(aaNetworkId, aaId)`, `Network` being `Testnet < Mainnet`
//!   (`BaseTypes.hs:885-888`). The raw reward-account header byte
//!   (`0xE_` key, `0xF_` script, low nibble = network) sorts the other way
//!   round on BOTH components.
//!
//! dugite's own `Ord` on `Credential` and `Voter` stays Key < Script: the
//! Plutus `Credential` order `txInfo` is built in is exactly that one. So the
//! encoders order explicitly, here, rather than trusting container iteration.

use dugite_primitives::credentials::Credential;
use dugite_primitives::redeemer_order::cmp_reward_account_ledger;
use dugite_primitives::transaction::Voter;
use std::collections::BTreeMap;

/// `Map AccountAddress v` entries (raw reward-account bytes) in ledger order.
pub(crate) fn accounts_in_ledger_order<V>(m: &BTreeMap<Vec<u8>, V>) -> Vec<(&Vec<u8>, &V)> {
    let mut v: Vec<(&Vec<u8>, &V)> = m.iter().collect();
    v.sort_by(|a, b| cmp_reward_account_ledger(a.0, b.0));
    v
}

/// `Map Voter v` entries in ledger order.
pub(crate) fn voters_in_ledger_order<V>(m: &BTreeMap<Voter, V>) -> Vec<(&Voter, &V)> {
    let mut v: Vec<(&Voter, &V)> = m.iter().collect();
    v.sort_by(|a, b| a.0.cmp_ledger(b.0));
    v
}

/// `(AccountAddress, v)` pairs (raw reward-account bytes), as a `Map` would order them. The sort
/// is stable; a repeated key keeps its first position (a `Map` holds each key once).
pub(crate) fn account_pairs_in_ledger_order<V>(m: &[(Vec<u8>, V)]) -> Vec<&(Vec<u8>, V)> {
    let mut v: Vec<&(Vec<u8>, V)> = m.iter().collect();
    v.sort_by(|a, b| cmp_reward_account_ledger(&a.0, &b.0));
    v
}

/// `Map (Credential r) v` entries in ledger order.
pub(crate) fn credential_map_in_ledger_order<V>(
    m: &BTreeMap<Credential, V>,
) -> Vec<(&Credential, &V)> {
    let mut v: Vec<(&Credential, &V)> = m.iter().collect();
    v.sort_by(|a, b| a.0.cmp_ledger(b.0));
    v
}

/// A `Set (Credential r)` in ledger order, each element once.
pub(crate) fn credential_set_in_ledger_order(items: &[Credential]) -> Vec<&Credential> {
    let mut v: Vec<&Credential> = items.iter().collect();
    v.sort_by(|a, b| a.cmp_ledger(b));
    v.dedup();
    v
}
