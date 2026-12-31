//! `query leios-committee`: the ledger's `QueryResultLeiosCommittee`, written as cardano-cli 12.0.0.0
//! writes it. The fixtures in `tests/fixtures/n2c_pool_state_12.json` hold what it printed.

use anyhow::{anyhow, Result};
use minicbor::Decoder;

use super::ledger_json::{fields, hash, maybe, object, or_null, string};
use super::ledger_state::rational;
use super::pool_state::bls_key;
use super::tx_metadata::Json;

/// The committee of the current epoch and that of the next one. Both are empty before Dijkstra
/// (cardano-ledger 12.0.1, `Api/State/Query.hs` L1031-1103).
pub(super) fn leios_committee(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "Leios committees")?;
    let current = seats(d)?;
    let future = maybe(d, seats)?;
    Ok(object([
        ("currentLeiosCommittee", current),
        ("futureLeiosCommittee", or_null(future)),
    ]))
}

/// A `Vector`, which the ledger's decoder reads only with its length.
fn seats(d: &mut Decoder<'_>) -> Result<Json> {
    let len = d
        .array()?
        .ok_or_else(|| anyhow!("a list without a length"))?;
    let seats = (0..len).map(|_| seat(d)).collect::<Result<_>>()?;
    Ok(Json::Array(seats))
}

fn seat(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 3, "seat")?;
    let weight = rational(d)?;
    let key = maybe(d, bls_key)?;
    let pool = hash::<28>(d)?;
    Ok(object([
        ("weight", weight),
        ("vKey", or_null(key.map(Json::String))),
        ("poolId", string(pool)),
    ]))
}
