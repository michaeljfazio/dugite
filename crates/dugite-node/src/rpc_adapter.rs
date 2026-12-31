//! `NodeRpcAdapter` — the bridge from `dugite-node` internals to the
//! `dugite-rpc` server's [`LedgerContext`] trait.
//!
//! Every method is implemented against [`SharedChainDb`] / [`LedgerState`] /
//! [`Mempool`] / the retained genesis + era-history state:
//!
//! * `tip`, `block_by_hash`, `block_at_slot`, `block_after`, `intersect`, `blocks_range`,
//!   `tx_by_hash` read the visible chain: the blocks that the ledger has validated, as peers
//!   are served them.
//! * `announced_block` — any stored block: a stream undoes blocks that have left the chain.
//! * `era_history` — issue #1009: real per-era `start`/`end` boundaries
//!   from `dugite_consensus::EraHistory::entries()`, the same source of
//!   truth the N2C `GetEraHistory` query uses
//!   (`node::query::build_era_summaries_with`). `protocol_params` per era stays
//!   unset — see `dugite_rpc::EraHistoryView`'s doc comment for why.
//! * `genesis` — issue #1009: the Shelley-genesis section of
//!   `GenesisView` from the retained `ShelleyGenesis`. Byron/Alonzo/Conway
//!   sections stay unset — those genesis structs aren't retained past
//!   `Node::new()` today; see `dugite_rpc::GenesisView`'s doc comment.

use std::sync::Arc;

use async_trait::async_trait;
use dugite_consensus::{Bound, EraHistory};
use dugite_ledger::LedgerState;
use dugite_mempool::Mempool;
use dugite_network::TxValidator;
use dugite_primitives::address::Address;
use dugite_primitives::block::Point;
use dugite_primitives::hash::{Hash32, TransactionHash};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::TransactionInput;
use dugite_rpc::{
    EraBoundaryView, EraHistoryView, EraSummary, GenesisView, LedgerContext, ParamsView, RawBlock,
    RawTx, RpcError, SubmitOutcome, TipFeed, TipInfo, TipPublisher, TipRollback, UtxoSnapshot,
};
use dugite_serialization::decode::decode_block_minimal;
use dugite_storage::chain_db::ChainDBError;
use dugite_storage::{ChainDB, ChainUpdate, SharedChainDb, StoredBlock};
use tokio::sync::{watch, OwnedRwLockReadGuard, RwLock};
use tracing::{debug, warn};

use crate::node::local_state::SettledLedger;

/// Convert an `EraHistory` `Bound` (slot/epoch + picoseconds RELATIVE to
/// system start) into an absolute-wall-clock `EraBoundaryView`, as the
/// `EraBoundary.time` proto field (ms since Unix epoch) requires. 1 ms =
/// 1_000_000_000 picoseconds (see `Bound::time_pico`'s own doc: 1 second
/// = 1_000_000_000_000 picoseconds).
fn era_boundary_view(b: &Bound, system_start_unix_ms: u128) -> EraBoundaryView {
    let relative_ms = b.time_pico / 1_000_000_000;
    let absolute_ms = system_start_unix_ms.saturating_add(relative_ms);
    EraBoundaryView {
        time_ms: absolute_ms.min(u64::MAX as u128) as u64,
        slot: b.slot,
        epoch: b.epoch,
    }
}

/// Parse a genesis `system_start` (RFC3339, e.g. `"2017-09-23T21:44:51Z"`)
/// into Unix seconds. Mirrors the parsing already used for slot-config
/// derivation (`genesis.rs::ShelleyGenesis::slot_config`) and tip-age
/// estimation (`node/mod.rs`) — one parse behavior, not a third copy.
/// Returns 0 on a malformed string (matches those call sites' fallback).
fn system_start_unix_seconds(system_start: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(system_start)
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// Map dugite-primitives `RedeemerTag` → `dugite_rpc::RedeemerPurpose`.
fn map_redeemer_tag(
    tag: &dugite_primitives::transaction::RedeemerTag,
) -> dugite_rpc::RedeemerPurpose {
    use dugite_primitives::transaction::RedeemerTag;
    match tag {
        RedeemerTag::Spend => dugite_rpc::RedeemerPurpose::Spend,
        RedeemerTag::Mint => dugite_rpc::RedeemerPurpose::Mint,
        RedeemerTag::Cert => dugite_rpc::RedeemerPurpose::Cert,
        RedeemerTag::Reward => dugite_rpc::RedeemerPurpose::Reward,
        RedeemerTag::Vote => dugite_rpc::RedeemerPurpose::Vote,
        RedeemerTag::Propose => dugite_rpc::RedeemerPurpose::Propose,
        RedeemerTag::Guarding => dugite_rpc::RedeemerPurpose::Unspecified,
    }
}

/// Concrete impl of [`LedgerContext`] backed by node internals.
pub struct NodeRpcAdapter {
    pub(crate) chain_db: Arc<SharedChainDb>,
    ledger: SettledLedger,
    pub(crate) mempool: Arc<Mempool>,
    pub(crate) tx_validator: Arc<dyn TxValidator>,
    pub(crate) slot_config: dugite_ledger::plutus::SlotConfig,
    /// Retained for `LedgerContext::genesis` (issue #1009) — `None` on
    /// networks/configs that don't supply a Shelley genesis file (should
    /// not happen in practice; `genesis()` falls back to a
    /// network_magic/security_param-only response in that case, same as
    /// before this field existed).
    pub(crate) shelley_genesis: Option<crate::genesis::ShelleyGenesis>,
    /// Retained for `LedgerContext::era_history` (issue #1009) — same
    /// `Arc<RwLock<_>>` `Node` itself holds, so era-boundary updates
    /// (hard forks) are visible here too without a second copy.
    pub(crate) era_history: Arc<RwLock<EraHistory>>,
}

impl NodeRpcAdapter {
    /// The submission, as every admission path runs it (`dugite_network::admit_when_room`): queue
    /// behind the other submitters, judge the tx (the mempool's capacity, then Phase-1 +
    /// Phase-2 validation, as N2C LocalTxSubmission does) and insert it through the one insert
    /// every path shares, charged the tx's full measure (its bytes, its redeemers' ExUnits and the
    /// reference-script bytes its inputs carry, not the scripts in its witness set, which are
    /// not part of Haskell's measure), stamped, under the local admission lock. A tx the pool has
    /// no room for waits for it, and is judged again; one the Phase-2 basis overtook is judged
    /// again, at most a bounded number of times.
    async fn submit_tx_waiting(&self, era: u16, raw_cbor: &[u8]) -> SubmitOutcome {
        use dugite_network::{AdmitError, TxValidationError};
        let verdict = dugite_network::admit_when_room(
            "rpc",
            self.tx_validator.as_ref(),
            false,
            era,
            raw_cbor,
            |charge, stamp| {
                let tx = dugite_serialization::decode_transaction(era, raw_cbor).map_err(|e| {
                    AdmitError::Other(Box::new(TxValidationError::Other(format!(
                        "decode failed: {e}"
                    ))))
                })?;
                let tx_hash = tx.hash;
                crate::node::serve::admit_validated(
                    &self.mempool,
                    tx_hash,
                    tx,
                    raw_cbor.len(),
                    charge,
                    dugite_mempool::TxOrigin::Local,
                    stamp,
                )
                .map(|_| tx_hash)
                .map_err(|e| crate::node::serve::admit_error_of(&e))
            },
        )
        .await;
        match verdict {
            Ok(Ok(hash)) => SubmitOutcome::Accepted { hash },
            // `admit_when_room` judges the tx again on this and never returns it.
            Ok(Err(AdmitError::StaleBasis)) => {
                tracing::warn!(
                    "RPC submit NOT admitted: the ledger or the mempool kept changing under validation"
                );
                SubmitOutcome::Rejected {
                    reason: "ledger changed during validation, resubmit".to_string(),
                }
            }
            Ok(Err(e)) => SubmitOutcome::Rejected {
                reason: format!("mempool admission failed: {e}"),
            },
            Err(e) => SubmitOutcome::Rejected {
                reason: format!("{e:?}"),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain_db: Arc<SharedChainDb>,
        ledger: SettledLedger,
        mempool: Arc<Mempool>,
        tx_validator: Arc<dyn TxValidator>,
        slot_config: dugite_ledger::plutus::SlotConfig,
        shelley_genesis: Option<crate::genesis::ShelleyGenesis>,
        era_history: Arc<RwLock<EraHistory>>,
    ) -> Self {
        Self {
            chain_db,
            ledger,
            mempool,
            tx_validator,
            slot_config,
            shelley_genesis,
            era_history,
        }
    }

    /// Pull (slot, hash, block_no, era) for a raw block CBOR via a
    /// minimal decode. Returns an internal error if the decode fails —
    /// this should never happen for blocks that ChainDB successfully
    /// admitted, so a failure here indicates on-disk corruption.
    ///
    /// The block is as node-to-client clients get it ([`ChainDB::for_clients`]).
    pub(crate) fn raw_block_from_cbor(db: &ChainDB, cbor: Vec<u8>) -> Result<RawBlock, RpcError> {
        let cbor = db
            .for_clients(cbor)
            .map_err(|e| RpcError::Internal(format!("chain_db for_clients: {e}")))?;
        let block = decode_block_minimal(&cbor)
            .map_err(|e| RpcError::Internal(format!("block decode failed: {e}")))?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(block.header.header_hash.as_ref());
        Ok(RawBlock {
            slot: block.header.slot.0,
            hash,
            block_number: block.header.block_number.0,
            era: block.era,
            cbor,
        })
    }
}

impl NodeRpcAdapter {
    /// The ledger at a block of the node's chain, never on the way of a fork switch.
    async fn ledger(&self) -> Result<OwnedRwLockReadGuard<LedgerState>, RpcError> {
        self.ledger
            .lock("gRPC")
            .await
            .map_err(RpcError::Unavailable)
    }

    /// What each redeemer of `tx` uses, or why its script fails or cannot be run; nothing if there
    /// is no telling them apart, or if `tx` is larger than a transaction may be.
    pub(crate) async fn script_reports(
        &self,
        tx: &dugite_primitives::transaction::Transaction,
    ) -> Result<Vec<dugite_rpc::RedeemerReport>, RpcError> {
        // The scripts run without the ledger: it is held only to look up what they need.
        let ledger = self.ledger().await?;
        let params = &ledger.epochs.protocol_params;
        // The byte is that of `isValid`, which the ledger does not count.
        let size = tx.raw_cbor.as_ref().map_or(0, |raw| raw.len() as u64);
        if size > params.max_tx_size.saturating_add(1) {
            return Ok(Vec::new());
        }
        let max_units = (params.max_tx_ex_units.steps, params.max_tx_ex_units.mem);
        let protocol_major = params.protocol_version_major as u32;
        // The LEDGER's cost models, exactly as admission hands them to the evaluator
        // (`validation/mod.rs`: `params.cost_models.to_cbor()`).
        let cost_models_cbor = eval_cost_models_cbor(params);
        let mut utxo = dugite_ledger::utxo::UtxoSet::new();
        for input in tx.all_inputs() {
            if let Some(output) = ledger.utxo.utxo_set.lookup(input) {
                utxo.insert(input.clone(), output);
            }
        }
        drop(ledger);
        let (tx, slot_config) = (tx.clone(), self.slot_config);
        let reports = evaluating(move || {
            dugite_ledger::evaluate_plutus_scripts_with_reports(
                &tx,
                &utxo,
                cost_models_cbor.as_deref(),
                max_units,
                &slot_config,
                protocol_major,
            )
        });
        let Some(Ok(reports)) = reports.await else {
            return Ok(Vec::new());
        };
        let reports = reports
            .into_iter()
            .map(|r| dugite_rpc::RedeemerReport {
                index: r.index,
                purpose: map_redeemer_tag(&r.tag),
                ex_units: (r.ex_units_cpu, r.ex_units_mem),
                logs: r.logs,
                error: r.error,
            })
            .collect();
        Ok(reports)
    }
}

/// Read the ChainDB for a client; `what` names the thing read, for the error.
fn visible<T>(
    db: &ChainDB,
    what: &str,
    read: impl FnOnce(&ChainDB) -> Result<T, ChainDBError>,
) -> Result<T, RpcError> {
    read(db).map_err(|e| RpcError::Internal(format!("cannot read {what}: {e}")))
}

/// The transaction `hash` as it can be submitted, if the stored block `cbor` puts it on the chain:
/// in its own body, or in the endorser block that it certifies.
pub(crate) fn tx_in_block(db: &ChainDB, cbor: Vec<u8>, hash: &TransactionHash) -> Option<RawTx> {
    use dugite_primitives::Era;
    let cbor = db
        .for_clients(cbor)
        .inspect_err(|e| warn!("The transactions of a stored block cannot be read: {e}"))
        .ok()?;
    let ids = decode_block_minimal(&cbor).ok()?.transactions;
    if ids.iter().all(|tx| tx.hash != *hash) {
        return None;
    }
    let block = dugite_serialization::decode_block(&cbor).ok()?;
    let tx = block.transactions.iter().find(|tx| tx.hash == *hash)?;
    if tx.era == Era::Byron {
        return None;
    }
    // The parts keep their bytes. The flag is there from Alonzo on, and a Dijkstra transaction
    // has it in a block only.
    let has_flag = (Era::Alonzo..Era::Dijkstra).contains(&tx.era);
    let mut out = dugite_serialization::encode_array_header(if has_flag { 4 } else { 3 });
    out.extend_from_slice(tx.raw_body_cbor.as_ref()?);
    out.extend_from_slice(tx.raw_witness_cbor.as_ref()?);
    if has_flag {
        out.extend(dugite_serialization::encode_bool(tx.is_valid));
    }
    match &tx.auxiliary_data {
        Some(auxiliary_data) => out.extend_from_slice(auxiliary_data.raw_cbor.as_ref()?),
        None => out.extend(dugite_serialization::encode_null()),
    }
    Some(RawTx {
        hash: *hash,
        cbor: out,
    })
}

/// How many evaluations asked for by RPC clients run at a time; the others wait their turn.
static EVALUATIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// `work` on the blocking pool, so that no thread of the runtime runs scripts. The turn is over
/// when `work` is, also if the client has gone. `None` if `work` panicked.
async fn evaluating<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let turn = EVALUATIONS.acquire().await.ok()?;
    let work = move || {
        let _turn = turn;
        work()
    };
    tokio::task::spawn_blocking(work).await.ok()
}

#[async_trait]
impl LedgerContext for NodeRpcAdapter {
    async fn tip(&self) -> Result<TipInfo, RpcError> {
        let db = self.chain_db.read().await;
        let tip = db.visible_tip_info();
        let hash = tip.point.hash().filter(|_| !tip.point.denotes_origin());
        let hash = hash.ok_or_else(|| RpcError::NotFound("chain tip not available".into()))?;
        // Look up the actual block to recover the era. Minor cost
        // (one minimal decode); the tip is queried often but blocks
        // are bounded ~72 KB and the decode is microseconds.
        let cbor = visible(&db, "the tip", |db| db.visible_block(hash))?
            .ok_or_else(|| RpcError::Internal("the tip's block is missing".into()))?;
        let raw = Self::raw_block_from_cbor(&db, cbor)?;
        Ok(TipInfo {
            slot: raw.slot,
            hash: raw.hash,
            block_number: tip.block_number.0,
            era: raw.era,
        })
    }

    async fn block_by_hash(&self, hash: &Hash32) -> Result<Option<RawBlock>, RpcError> {
        let db = self.chain_db.read().await;
        let cbor = visible(&db, "a block", |db| db.visible_block(hash))?;
        cbor.map(|cbor| Self::raw_block_from_cbor(&db, cbor))
            .transpose()
    }

    async fn announced_block(&self, hash: &Hash32) -> Result<Option<RawBlock>, RpcError> {
        let db = self.chain_db.read().await;
        let cbor = visible(&db, "an announced block", |db| db.get_block(hash))?;
        cbor.map(|cbor| Self::raw_block_from_cbor(&db, cbor))
            .transpose()
    }

    async fn block_at_slot(&self, slot: u64) -> Result<Option<RawBlock>, RpcError> {
        let db = self.chain_db.read().await;
        let block = visible(&db, "a slot", |db| db.visible_at_or_after(SlotNo(slot)))?;
        block
            .filter(|(at, _, _)| at.0 == slot)
            .map(|(_, _, cbor)| Self::raw_block_from_cbor(&db, cbor))
            .transpose()
    }

    async fn block_after(&self, slot: u64) -> Result<Option<RawBlock>, RpcError> {
        let Some(slot) = slot.checked_add(1) else {
            return Ok(None);
        };
        let db = self.chain_db.read().await;
        let block = visible(&db, "a slot", |db| db.visible_at_or_after(SlotNo(slot)))?;
        block
            .map(|(_, _, cbor)| Self::raw_block_from_cbor(&db, cbor))
            .transpose()
    }

    async fn intersect(&self, points: &[Point]) -> Result<Option<Point>, RpcError> {
        let db = self.chain_db.read().await;
        // Scan from newest-slot to oldest: ChainSync intersection
        // semantics return the LATEST point that exists. Origin is
        // always valid as a fallback.
        let mut sorted: Vec<&Point> = points.iter().collect();
        sorted.sort_by_key(|p| std::cmp::Reverse(p.slot().map(|s| s.0).unwrap_or(0)));
        for point in sorted {
            match point {
                Point::Origin => return Ok(Some(Point::Origin)),
                Point::Specific(slot, hash) => {
                    let at = visible(&db, "a point", |db| db.visible_slot_of(hash))?;
                    if at == Some(*slot) {
                        return Ok(Some(point.clone()));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn blocks_range(
        &self,
        from_slot: u64,
        to_slot: u64,
        limit: usize,
    ) -> Result<Vec<RawBlock>, RpcError> {
        let db = self.chain_db.read().await;
        let mut out = Vec::new();
        let mut next = visible(&db, "a range", |db| {
            db.visible_at_or_after(SlotNo(from_slot))
        })?;
        while let Some((slot, hash, cbor)) = next {
            if slot.0 > to_slot || out.len() == limit {
                break;
            }
            out.push(Self::raw_block_from_cbor(&db, cbor)?);
            next = visible(&db, "a range", |db| {
                db.next_visible(&Point::Specific(slot, hash))
            })?;
        }
        Ok(out)
    }

    async fn utxo_by_ref(&self, refs: &[TransactionInput]) -> Result<Vec<UtxoSnapshot>, RpcError> {
        let ledger = self.ledger().await?;
        let mut out = Vec::with_capacity(refs.len());
        for input in refs {
            if let Some(output) = ledger.utxo.utxo_set.lookup(input) {
                out.push(UtxoSnapshot {
                    ref_: input.clone(),
                    output,
                    slot: None,
                });
            }
        }
        Ok(out)
    }

    async fn utxos_by_address(&self, addr: &Address) -> Result<Vec<UtxoSnapshot>, RpcError> {
        let ledger = self.ledger().await?;
        Ok(ledger
            .utxo
            .utxo_set
            .outputs_for_address(addr)
            .into_iter()
            .map(|(input, output)| UtxoSnapshot {
                ref_: input,
                output,
                slot: None,
            })
            .collect())
    }

    async fn utxos_by_payment_credential(
        &self,
        cred: &Hash32,
    ) -> Result<Vec<UtxoSnapshot>, RpcError> {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;

        // Hash32 is the padded form (28 hash bytes + 4 zero bytes).
        // Extract the first 28 bytes as the credential payload.
        let mut h28 = [0u8; 28];
        h28.copy_from_slice(&cred.as_ref()[..28]);
        let h28 = Hash28::from_bytes(h28);

        let ledger = self.ledger().await?;
        // Try VerificationKey first (most common), then Script.
        let mut out: Vec<UtxoSnapshot> = Vec::new();
        let cap = 5_000;

        let key_cred = Credential::VerificationKey(h28);
        for (input, output) in ledger
            .utxo
            .utxo_set
            .outputs_for_payment_credential(&key_cred, cap)
        {
            out.push(UtxoSnapshot {
                ref_: input,
                output,
                slot: None,
            });
        }

        if out.len() < cap {
            let script_cred = Credential::Script(h28);
            for (input, output) in ledger
                .utxo
                .utxo_set
                .outputs_for_payment_credential(&script_cred, cap - out.len())
            {
                out.push(UtxoSnapshot {
                    ref_: input,
                    output,
                    slot: None,
                });
            }
        }

        Ok(out)
    }

    async fn utxos_by_asset(
        &self,
        policy: &Hash32,
        name: Option<&[u8]>,
    ) -> Result<Vec<UtxoSnapshot>, RpcError> {
        use dugite_primitives::hash::Hash28;
        let mut policy_h = [0u8; 28];
        policy_h.copy_from_slice(&policy.as_ref()[..28]);
        let policy_h = Hash28::from_bytes(policy_h);

        let ledger = self.ledger().await?;
        let cap = 5_000;
        Ok(ledger
            .utxo
            .utxo_set
            .outputs_for_asset(&policy_h, name, cap)
            .into_iter()
            .map(|(input, output)| UtxoSnapshot {
                ref_: input,
                output,
                slot: None,
            })
            .collect())
    }

    async fn params_at_tip(&self) -> Result<ParamsView, RpcError> {
        let ledger = self.ledger().await?;
        let params = ledger.epochs.protocol_params.clone();
        let pv = params.protocol_version_major;
        Ok(ParamsView {
            params: Arc::new(params),
            protocol_version_major: pv,
        })
    }

    /// The ledger's era as the node's own tx admission reads it:
    /// `EraHistory::current_era`, the source `serve.rs`'s `validate_tx` matches a
    /// submitted tx's era against (never the protocol version; #985).
    async fn current_era(&self) -> Result<dugite_primitives::Era, RpcError> {
        Ok(self.era_history.read().await.current_era())
    }

    async fn era_history(&self) -> Result<EraHistoryView, RpcError> {
        // Issue #1009: real per-era boundaries from the SAME EraHistory
        // `Node` maintains for the N2C GetEraHistory query
        // (`node::query::build_era_summaries_with`) — one source of truth, not a
        // second derivation. `entries()` carries the era tag directly, so no
        // separate protocol-version-to-era guess is needed (the N2C exports
        // carry it too).
        let eh = self.era_history.read().await;
        // System start (ms) needed to turn each boundary's
        // system-start-relative `time_pico` into an absolute wall-clock
        // ms timestamp, as `EraBoundary.time` requires.
        let system_start_ms = self
            .shelley_genesis
            .as_ref()
            .map(|sg| system_start_unix_seconds(&sg.system_start).saturating_mul(1_000) as u128)
            .unwrap_or(0);
        let summaries = eh
            .entries()
            .iter()
            .map(|entry| EraSummary {
                era: entry.era,
                start: era_boundary_view(&entry.start, system_start_ms),
                end: entry
                    .end
                    .as_ref()
                    .map(|b| era_boundary_view(b, system_start_ms)),
                slot_length_ms: entry.params.slot_length_ms as u32,
                epoch_length_slots: entry.params.epoch_size as u32,
            })
            .collect();
        Ok(EraHistoryView { summaries })
    }

    async fn genesis(&self) -> Result<GenesisView, RpcError> {
        // Issue #1009: the Shelley-genesis section, from the genesis
        // struct `Node` retains for its own startup (`Node::shelley_genesis`).
        // Byron/Alonzo/Conway sections are NOT populated — those genesis
        // structs are parsed once during `Node::new()` and dropped rather
        // than retained; see `dugite_rpc::GenesisView`'s doc comment for
        // the full accounting of what's deliberately left out and why.
        let Some(sg) = self.shelley_genesis.as_ref() else {
            // No Shelley genesis file configured — should not happen for
            // a real network, but fail open to an empty-but-valid
            // response rather than Err, matching this method's
            // pre-#1009 behaviour for missing data.
            return Ok(GenesisView::default());
        };
        Ok(GenesisView {
            network_magic: sg.network_magic as u32,
            network_id: sg.network_id.clone(),
            system_start_unix: system_start_unix_seconds(&sg.system_start),
            security_param: sg.security_param as u32,
            epoch_length: sg.epoch_length as u32,
            // utxorpc's `slot_length` is whole seconds, as the genesis file writes it on every
            // public network; a sub-second length truncates (its exact value is in the era
            // summaries' `slot_length_ms`).
            slot_length: (sg.slot_length.as_micros() / 1_000_000) as u32,
            max_lovelace_supply: sg.max_lovelace_supply,
            max_kes_evolutions: sg.max_k_e_s_evolutions as u32,
            slots_per_kes_period: sg.slots_per_k_e_s_period as u32,
            update_quorum: sg.update_quorum as u32,
            active_slots_coeff: i32::try_from(sg.active_slots_coeff.numerator())
                .ok()
                .zip(u32::try_from(sg.active_slots_coeff.denominator()).ok()),
        })
    }

    async fn submit_tx(&self, era: u16, raw_cbor: &[u8]) -> SubmitOutcome {
        self.submit_tx_waiting(era, raw_cbor).await
    }

    async fn eval_tx(
        &self,
        era: u16,
        raw_cbor: &[u8],
    ) -> Result<dugite_rpc::EvalOutcome, RpcError> {
        // 1. Phase-1 + Phase-2 validation via the same LedgerTxValidator
        //    instance N2C uses. Failure messages flow through verbatim
        //    so clients see the structured TxValidationError reason.
        let (validator, bytes) = (self.tx_validator.clone(), raw_cbor.to_vec());
        let validation = evaluating(move || {
            let verdict = validator.validate_tx(era, &bytes);
            verdict.err().map(|e| format!("{e:?}"))
        })
        .await;

        // 2. Decode (separately, so a successful validation can still
        //    surface fee / per-redeemer reports). On decode failure we
        //    fall back to the bare error+fee=0 shape.
        let decoded = dugite_serialization::decode_transaction(era, raw_cbor);
        let fee = decoded.as_ref().map(|tx| tx.body.fee.0).unwrap_or(0);

        // 3. Run Phase-2 with per-redeemer reports. We don't need the
        //    validator's pass/fail (already in `validation`), but the
        //    reports surface ex_units + traces back to the client.
        //    Skip when the tx has no Plutus redeemers — keeps the
        //    happy-path fast.
        let mut redeemers = Vec::new();
        if let Ok(tx) = decoded.as_ref() {
            if dugite_ledger::plutus::has_plutus_scripts(tx) {
                redeemers = self.script_reports(tx).await?;
            }
        }

        Ok(dugite_rpc::EvalOutcome {
            fee,
            error: validation.unwrap_or_else(|| Some("the validation did not end".to_string())),
            redeemers,
        })
    }

    async fn utxos_filter(
        &self,
        keep: &(dyn for<'a> Fn(&'a UtxoSnapshot) -> bool + Send + Sync),
        cap: usize,
    ) -> Result<Vec<UtxoSnapshot>, RpcError> {
        // O(N) walk over the in-memory UTxO set. LSM-backed backends
        // delegate to `scan_all` which streams ~256 chunks at a time so
        // peak memory stays bounded; we still cap the returned vector.
        let ledger = self.ledger().await?;
        let mut out: Vec<UtxoSnapshot> = Vec::new();
        let mut full = false;
        ledger.utxo.utxo_set.scan_all(|input, output| {
            if full {
                return;
            }
            let snap = UtxoSnapshot {
                ref_: input.clone(),
                output: output.clone(),
                slot: None,
            };
            let matched = keep(&snap);
            if matched {
                out.push(snap);
                if out.len() >= cap {
                    full = true;
                }
            }
        });
        Ok(out)
    }

    async fn datum_by_hash(&self, hash: &Hash32) -> Result<Option<Vec<u8>>, RpcError> {
        use dugite_primitives::transaction::OutputDatum;

        // 1) Scan the in-memory UTxO set for an inline datum matching
        //    the hash. Bounded by the UTxO set size (#403 mitigation:
        //    via `scan_all` chunk streaming).
        let ledger = self.ledger().await?;
        let target = *hash;
        let mut found: Option<Vec<u8>> = None;
        ledger.utxo.utxo_set.scan_all(|_input, output| {
            if found.is_some() {
                return;
            }
            if let OutputDatum::InlineDatum { data, raw_cbor } = &output.datum {
                let cbor = raw_cbor
                    .clone()
                    .unwrap_or_else(|| dugite_serialization::encode_plutus_data(data));
                let h = dugite_primitives::hash::blake2b_256(&cbor);
                if h == target {
                    found = Some(cbor);
                }
            }
        });
        drop(ledger);
        if found.is_some() {
            return Ok(found);
        }

        // 2) Walk the mempool transactions and check their witness sets
        //    for plutus_data hash matches.
        for hash_id in self.mempool.tx_hashes_ordered() {
            if let Some(tx) = self.mempool.get_tx(&hash_id) {
                for datum in &tx.witness_set.plutus_data {
                    let cbor = dugite_serialization::encode_plutus_data(datum);
                    let h = dugite_primitives::hash::blake2b_256(&cbor);
                    if h == target {
                        return Ok(Some(cbor));
                    }
                }
            }
        }

        Ok(None)
    }

    async fn tx_by_hash(&self, hash: &TransactionHash) -> Result<Option<RawTx>, RpcError> {
        // 1) Mempool fast path.
        if let Some(tx) = self.mempool.get_tx(hash) {
            return Ok(Some(RawTx {
                hash: tx.hash,
                cbor: tx.raw_cbor.unwrap_or_default(),
            }));
        }

        // 2) Bounded scan of recent volatile blocks. We walk back at
        //    most TX_BY_HASH_BLOCK_WINDOW blocks from the tip; tx
        //    lookups outside that window require a chain-wide tx index
        //    (separate feature; tracked in the docs/Limitations section).
        const TX_BY_HASH_BLOCK_WINDOW: u64 = 2_160; // ~12 h on mainnet
        let db = self.chain_db.read().await;
        let Some(tip_slot) = db.visible_tip().slot() else {
            return Ok(None);
        };
        let from = tip_slot.0.saturating_sub(TX_BY_HASH_BLOCK_WINDOW * 20);
        let mut next = visible(&db, "a range", |db| db.visible_at_or_after(SlotNo(from)))?;
        while let Some((slot, block, cbor)) = next {
            if let Some(tx) = tx_in_block(&db, cbor, hash) {
                return Ok(Some(tx));
            }
            next = visible(&db, "a range", |db| {
                db.next_visible(&Point::Specific(slot, block))
            })?;
        }
        Ok(None)
    }

    async fn ledger_state(&self) -> Result<dugite_rpc::LedgerStateView, RpcError> {
        // All of it from the ledger under one lock: the selected chain can end elsewhere.
        let ledger = self.ledger().await?;
        let tip = &ledger.tip;
        let Point::Specific(SlotNo(slot), hash) = tip.point else {
            let why = "ledger_state: the ledger has no block yet".into();
            return Err(RpcError::NotFound(why));
        };
        let block_number = tip.block_number.0;
        let epoch = ledger.epoch_of_slot(slot);
        let slot_in_epoch = slot.saturating_sub(ledger.first_slot_of_epoch(epoch));
        let pv = ledger.epochs.protocol_params.protocol_version_major;
        let era = dugite_primitives::block::ProtocolVersion {
            major: pv,
            minor: 0,
        }
        .era();
        Ok(dugite_rpc::LedgerStateView {
            tip: TipInfo {
                slot,
                hash: *hash.as_bytes(),
                block_number,
                era,
            },
            epoch,
            slot_in_epoch,
        })
    }

    async fn mempool_snapshot(&self) -> Result<Vec<RawTx>, RpcError> {
        let hashes = self.mempool.tx_hashes_ordered();
        let mut out = Vec::with_capacity(hashes.len());
        for hash in hashes {
            if let Some(tx) = self.mempool.get_tx(&hash) {
                out.push(RawTx {
                    hash: tx.hash,
                    cbor: tx.raw_cbor.unwrap_or_default(),
                });
            }
        }
        Ok(out)
    }

    async fn mempool_contains(&self, hash: &TransactionHash) -> bool {
        self.mempool.contains(hash)
    }
}

/// Publish what happens to the visible chain from now on, in order, to the RPC streams: a
/// follower as each peer is one, so a stream is told of nothing that peers are not. Ends with
/// the shutdown, or when a visible block cannot be read. The streams end with it, instead of
/// getting a chain with a hole.
pub fn spawn_tip_forwarder(
    chain_db: Arc<SharedChainDb>,
    publisher: TipPublisher,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut follower = {
            let db = chain_db.read().await;
            let mut follower = db.followers().follow_within();
            let tip = db.visible_tip();
            // The tip is on the chain. The instruction to go there is for this follower only.
            let there = db.follow_from(&mut follower, &tip);
            let there =
                there.and_then(|there| Ok(there && db.instruction(&mut follower)?.is_some()));
            if !matches!(there, Ok(true)) {
                tracing::error!(%tip, ?there, "gRPC tip feed: cannot follow the chain from its tip");
                return;
            }
            follower
        };
        let mut changes = follower.changes();
        loop {
            changes.borrow_and_update();
            loop {
                let next = chain_db.read().await.instruction(&mut follower);
                match next {
                    Ok(None) => break,
                    Ok(Some(ChainUpdate::RollBack(to))) => {
                        publisher.announce_rollback(rolled_back(&to))
                    }
                    Ok(Some(ChainUpdate::AddBlock(block))) => match tip_of(&block) {
                        Ok(tip) => publisher.announce_apply(tip),
                        Err(e) => {
                            tracing::error!(error = %e, "gRPC tip feed: a block of our chain does not decode");
                            return;
                        }
                    },
                    Err(e) => {
                        tracing::error!(error = %e, "gRPC tip feed: cannot read the next block of our chain");
                        return;
                    }
                }
            }
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        debug!("dugite-rpc tip forwarder: shutdown signalled, exiting");
                        return;
                    }
                }
                changed = changes.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    })
}

fn rolled_back(to: &Point) -> TipRollback {
    TipRollback {
        slot: to.slot().map_or(0, |slot| slot.0),
        hash: to.hash().map_or([0; 32], |hash| *hash.as_bytes()),
    }
}

fn tip_of((slot, hash, cbor): &StoredBlock) -> Result<TipInfo, String> {
    let block = dugite_serialization::decode::decode_block_minimal(cbor);
    let block = block.map_err(|e| e.to_string())?;
    Ok(TipInfo {
        slot: slot.0,
        hash: *hash.as_bytes(),
        block_number: block.header.block_number.0,
        era: block.era,
    })
}

/// Builds a fresh [`TipFeed`] suitable for handing to
/// [`dugite_rpc::RpcServer::start`]. Returns the feed + its publisher.
pub fn build_tip_feed() -> (TipFeed, TipPublisher) {
    TipFeed::new()
}

/// The cost models `eval_tx` hands the evaluator: the LEDGER's, as admission does
/// (`validation/mod.rs`, Phase-2 branch: `params.cost_models.to_cbor()`). `None` would make the
/// evaluator charge its built-in defaults.
fn eval_cost_models_cbor(
    params: &dugite_primitives::protocol_params::ProtocolParameters,
) -> Option<Vec<u8>> {
    params.cost_models.to_cbor()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `EvalTx` evaluates with the ledger's cost models, never with none. A ledger that
    /// carries a V3 model reports it; a different model reports different bytes (so the value
    /// really is read from the ledger and not a constant).
    #[test]
    fn eval_tx_uses_the_ledgers_cost_models() {
        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        params.cost_models.plutus_v3 = Some(vec![7; 297]);
        let a = eval_cost_models_cbor(&params).expect("the ledger's models are passed on");
        assert_eq!(Some(a.clone()), params.cost_models.to_cbor());
        params.cost_models.plutus_v3 = Some(vec![8; 297]);
        let b = eval_cost_models_cbor(&params).expect("passed on");
        assert_ne!(a, b, "the bytes follow the ledger's models");
    }

    // ─── system_start_unix_seconds ─────────────────────────────────────

    #[test]
    fn system_start_unix_seconds_parses_real_genesis_timestamps() {
        // Mainnet shelley-genesis.json systemStart.
        assert_eq!(
            system_start_unix_seconds("2019-07-24T20:20:16Z"),
            1_563_999_616
        );
        // Preview.
        assert_eq!(
            system_start_unix_seconds("2022-10-25T00:00:00Z"),
            1_666_656_000
        );
    }

    #[test]
    fn system_start_unix_seconds_falls_back_to_zero_on_malformed_input() {
        assert_eq!(system_start_unix_seconds("not a date"), 0);
        assert_eq!(system_start_unix_seconds(""), 0);
    }

    // ─── era_boundary_view ──────────────────────────────────────────────

    #[test]
    fn era_boundary_view_adds_system_start_to_relative_time() {
        let bound = Bound {
            time_pico: 4_492_800u128 * 20_000 * 1_000_000_000, // 4,492,800 Byron slots @ 20s
            slot: 4_492_800,
            epoch: 208,
        };
        // Mainnet system start, ms.
        let system_start_ms = 1_506_203_091_000u128;
        let view = era_boundary_view(&bound, system_start_ms);
        // relative_ms = 4_492_800 * 20_000 = 89_856_000_000 ms
        assert_eq!(view.time_ms, 1_506_203_091_000 + 89_856_000_000);
        assert_eq!(view.slot, 4_492_800);
        assert_eq!(view.epoch, 208);
    }

    #[test]
    fn era_boundary_view_at_system_start_is_the_system_start_time() {
        let bound = Bound {
            time_pico: 0,
            slot: 0,
            epoch: 0,
        };
        let view = era_boundary_view(&bound, 1_666_656_000_000);
        assert_eq!(view.time_ms, 1_666_656_000_000);
        assert_eq!(view.slot, 0);
        assert_eq!(view.epoch, 0);
    }
}

#[cfg(test)]
#[path = "../../dugite-rpc/tests/common/certificate.rs"]
mod certificate;

#[cfg(test)]
mod admission_stamp_tests {
    use super::*;
    use dugite_network::TxValidationError;
    use dugite_rpc::LedgerContext;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// A validator that accepts every tx and advances the mempool's Phase-2 generation WHILE it
    /// validates (the boundary block landing mid-validation) for its first `advance_first`
    /// calls.
    struct AdvancesWhileValidating {
        mempool: Arc<Mempool>,
        validations: AtomicUsize,
        advance_first: usize,
    }
    impl TxValidator for AdvancesWhileValidating {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(std::future::ready(dugite_network::AdmissionState::default()))
        }
        fn admission_turn(
            &self,
            _remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(std::future::ready(dugite_network::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn admission_stamp(&self) -> Option<u64> {
            Some(self.mempool.phase2_generation())
        }
        fn validate_tx(&self, _era_id: u16, _tx_bytes: &[u8]) -> Result<(), TxValidationError> {
            if self.validations.fetch_add(1, SeqCst) < self.advance_first {
                self.mempool.advance_phase2_generation();
            }
            Ok(())
        }
    }

    fn conway_fixture_tx() -> (Vec<u8>, Hash32) {
        let path = format!(
            "{}/../dugite-serialization/tests/test_vectors/conway.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        let block = dugite_serialization::decode_block(
            &hex::decode(std::fs::read_to_string(path).expect("fixture").trim()).expect("hex"),
        )
        .expect("fixture block");
        let tx = block.transactions.first().expect("a tx");
        (tx.raw_cbor.clone().expect("tx bytes"), tx.hash)
    }

    /// The adapter over an empty ChainDB in `dir`.
    fn adapter(
        dir: &std::path::Path,
        mempool: Arc<Mempool>,
        validator: Arc<dyn TxValidator>,
    ) -> NodeRpcAdapter {
        let era_history = EraHistory::from_genesis(
            dugite_consensus::EraParams {
                epoch_size: 21600,
                slot_length_ms: 20000,
                safe_zone: 4320,
                genesis_window: 4320,
            },
            dugite_consensus::EraParams {
                epoch_size: 432000,
                slot_length_ms: 1000,
                safe_zone: 129600,
                genesis_window: 129600,
            },
            0,
        );
        NodeRpcAdapter::new(
            Arc::new(dugite_storage::SharedChainDb::new(
                dugite_storage::ChainDB::open(dir).expect("ChainDB"),
            )),
            SettledLedger::alone(Arc::new(RwLock::new(LedgerState::new(
                dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
            )))),
            mempool,
            validator,
            dugite_ledger::plutus::SlotConfig::preview(),
            None,
            Arc::new(RwLock::new(era_history)),
        )
    }

    /// The gRPC server with `Rpc.Tls`, over the node's adapter and with the crates the
    /// node links. These have two rustls backends, so rustls has no default one, and
    /// a server that asks for it panics.
    #[tokio::test]
    async fn the_grpc_server_answers_over_tls() {
        use dugite_rpc::proto::v1beta::submit::submit_service_client::SubmitServiceClient;
        use dugite_rpc::proto::v1beta::submit::EvalTxRequest;
        use tonic::transport::{Certificate, ClientTlsConfig, Endpoint};

        let dir = tempfile::tempdir().expect("tempdir");
        let (cert_path, key_path) = certificate::write_to(dir.path());
        let ca = Certificate::from_pem(std::fs::read(&cert_path).unwrap());
        let mempool = Arc::new(Mempool::new(dugite_mempool::MempoolConfig::default()));
        let validator = Arc::new(AdvancesWhileValidating {
            mempool: mempool.clone(),
            validations: AtomicUsize::new(0),
            advance_first: 0,
        });
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let mut server = dugite_rpc::RpcServer::start(
            Arc::new(dugite_rpc::RpcConfig {
                port: 0,
                tls: Some(dugite_rpc::RpcTlsConfig {
                    cert_path,
                    key_path,
                }),
                ..Default::default()
            }),
            Arc::new(adapter(dir.path(), mempool.clone(), validator)),
            build_tip_feed().0,
            dugite_rpc::MempoolFeed::new(mempool.tx_events()),
            dugite_rpc::noop_metrics(),
            stopped,
        )
        .await
        .expect("start");

        let call = async {
            let tls = ClientTlsConfig::new()
                .ca_certificate(ca)
                .domain_name("localhost");
            let channel = Endpoint::from_shared(format!("https://{}", server.local_addr))
                .unwrap()
                .tls_config(tls)
                .unwrap()
                .connect()
                .await
                .expect("connect with TLS");
            let mut client = SubmitServiceClient::new(channel);
            client.eval_tx(EvalTxRequest::default()).await.unwrap_err()
        };
        let status = tokio::select! {
            biased;
            ended = &mut server.join => panic!("the server task ended: {ended:?}"),
            status = call => status,
        };
        // Of the service: the request has no transaction.
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status}");
        stop.send(true).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(30), server.join)
            .await
            .expect("the server did not stop");
    }

    /// The REAL `NodeRpc::submit_tx` of the adapter, on a real mempool, with a validator the
    /// basis overtakes for its first `advance_first` validations. Returns the outcome, the
    /// number of validations and whether the tx is in the pool.
    async fn submit_overtaken(advance_first: usize) -> (SubmitOutcome, usize, bool) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mempool = Arc::new(Mempool::new(dugite_mempool::MempoolConfig::default()));
        let validator = Arc::new(AdvancesWhileValidating {
            mempool: mempool.clone(),
            validations: AtomicUsize::new(0),
            advance_first,
        });
        let adapter = adapter(tmp.path(), mempool.clone(), validator.clone());
        let (bytes, hash) = conway_fixture_tx();
        let outcome = adapter.submit_tx(6, &bytes).await;
        (
            outcome,
            validator.validations.load(SeqCst),
            mempool.contains(&hash),
        )
    }

    /// `submit_tx` reads the stamp BEFORE it validates and validates again when the basis moved
    /// in between: a basis change during the first validation costs one more validation, not a
    /// rejection. Reading the stamp after the validation admits at once (one validation);
    /// disabling the retry rejects the tx.
    #[tokio::test]
    async fn an_rpc_submit_overtaken_by_a_basis_change_is_validated_again() {
        let (outcome, validations, pooled) = submit_overtaken(1).await;
        assert!(
            matches!(outcome, SubmitOutcome::Accepted { .. }),
            "a valid tx is not refused for the race: {outcome:?}"
        );
        assert_eq!(validations, 2, "validated again after the stale insert");
        assert!(pooled);
    }

    /// However often the basis moves under the validation, the tx is validated once more for
    /// each move and accepted: no submit is answered "ledger changed during validation".
    #[tokio::test]
    async fn an_rpc_submit_whose_basis_moves_any_number_of_times_is_accepted() {
        for moves in [
            dugite_network::MAX_STALE_BASIS_RETRIES + 1,
            dugite_network::MAX_STALE_BASIS_RETRIES + 2,
            17,
        ] {
            let (outcome, validations, pooled) = submit_overtaken(moves).await;
            assert!(
                matches!(outcome, SubmitOutcome::Accepted { .. }),
                "{moves} moves: a valid tx is not refused: {outcome:?}"
            );
            assert_eq!(validations, moves + 1, "{moves} moves");
            assert!(pooled, "{moves} moves");
        }
    }
}
