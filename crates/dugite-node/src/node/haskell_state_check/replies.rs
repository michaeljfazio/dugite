//! The replies of cardano-node to local state queries, against dugite's for the same block.
//!
//! A folder has one file per query, `<name>.cbor` with the bytes of the reply (what `GetCBOR`
//! wraps), and `point.json`: the block (`slot`, `hash`) and under `queries` the query that each
//! name stands for.

use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::Network;
use crate::node::n2c_query::{self, QueryHandler};
use crate::node::query::QueryConstants;

pub(super) struct Replies {
    dir: PathBuf,
    pub point: Point,
    /// The name, the tag and the arguments as CBOR.
    queries: Vec<(String, u32, Vec<u8>)>,
}

impl Replies {
    pub fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("point.json");
        let text = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let json: serde_json::Value = serde_json::from_slice(&text)?;
        let slot = json["slot"].as_u64().context("point.json: no slot")?;
        let hash = json["hash"].as_str().context("point.json: no hash")?;
        let mut queries = Vec::new();
        for (name, entry) in json["queries"].as_object().context("point.json: queries")? {
            // `[query, bytes, seconds]`; one that failed has a text in place of the query.
            let Some([tag, arguments @ ..]) = entry[0].as_array().map(Vec::as_slice) else {
                continue;
            };
            let tag = tag.as_u64().and_then(|t| u32::try_from(t).ok());
            let tag = tag.with_context(|| format!("{name}: no query"))?;
            let mut cbor = Vec::new();
            for argument in arguments {
                let none = argument.as_array().is_some_and(Vec::is_empty);
                ensure!(none, "{name}: only `Nothing` is known as an argument");
                cbor.push(0x80);
            }
            queries.push((name.clone(), tag, cbor));
        }
        ensure!(!queries.is_empty(), "{}: no query", path.display());
        Ok(Replies {
            dir: dir.to_owned(),
            point: Point::Specific(SlotNo(slot), Hash32::from_hex(hash)?),
            queries,
        })
    }

    /// Compare every reply with that of dugite, whose state is `ledger`. A reply of dugite that
    /// differs is written to `out`. The result: how many differ.
    pub fn check(&self, ledger: &LedgerState, network: &Network, out: &Path) -> Result<usize> {
        let genesis = network.shelley_genesis.as_ref();
        let magic = genesis.map_or(0, |g| g.network_magic);
        let constants = QueryConstants::new(genesis, String::new(), magic, ledger.security_param);
        // No reply here depends on the history of the eras.
        let params = dugite_consensus::era_history::EraParams {
            epoch_size: ledger.epoch_length,
            slot_length_ms: 1_000,
            safe_zone: 0,
            genesis_window: 0,
        };
        let eras = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
        let mut handler = QueryHandler::new(12);
        let state = constants.state_of(ledger, 0, &eras);
        let committee = n2c_query::stake::handle_leios_committee(&state);
        handler.update_state(state);

        println!(
            "\ndugite's replies against cardano-node's, after {}:",
            self.point
        );
        let mut different = 0;
        for (name, tag, arguments) in &self.queries {
            let path = self.dir.join(format!("{name}.cbor"));
            let theirs =
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let mut arguments = minicbor::Decoder::new(arguments);
            let ours = n2c_query::encode_result_value(&match tag {
                41 => committee.clone(),
                _ => handler.handle_shelley_query(*tag, &mut arguments),
            });
            if ours == theirs {
                println!("  {name}: {} bytes, equal", theirs.len());
                continue;
            }
            different += 1;
            std::fs::create_dir_all(out)?;
            let file = out.join(format!("{name}.cbor"));
            std::fs::write(&file, &ours)?;
            let at = ours.iter().zip(&theirs).take_while(|(l, r)| l == r).count();
            println!(
                "  {name}: DIFFERENT from byte {at} on, dugite {} bytes, cardano-node {}; \
                 dugite's is in {}",
                ours.len(),
                theirs.len(),
                file.display()
            );
        }
        Ok(different)
    }
}
