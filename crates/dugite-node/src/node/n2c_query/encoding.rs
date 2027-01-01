//! CBOR encoding helpers for LocalStateQuery responses.
//!
//! This module contains `encode_query_result` (the top-level serializer) and
//! all supporting encode helpers.  The HFC wrapper logic (EitherMismatch Right
//! / QueryAnytime / QueryHardFork) lives here so that the dispatch layer in
//! `mod.rs` stays thin.

use crate::ledger_peers::RelayAccessPoint;
use crate::node::n2c_query::types::{
    DRepDelegationGroup, DRepKey, GovActionId, LedgerPeerSnapshotPools, ProposalSnapshot,
    ProtocolParamsSnapshot, QueryResult, RelaySnapshot, ShelleyBasedEra, ShelleyPParamsSnapshot,
    SnapshotStakeData, UtxoSnapshot,
};
use dugite_ledger::state::{EbAnnouncement, LeiosSeat, RegisteredBlsKey};
use dugite_network::protocol::local_state_query::server::REPLY_PIECE;
use dugite_primitives::dijkstra_params::DIJKSTRA_PARAM_COUNT;
use dugite_primitives::transaction::GovAction;

// ─── Top-level result encoder ────────────────────────────────────────────────

/// Encode a `QueryResult` as a full N2C `MsgResult` response.
///
/// Wire format:
/// ```text
/// [4, result]                          -- QueryAnytime / QueryHardFork / top-level
/// [4, [result]]                        -- BlockQuery (EitherMismatch success: array(1))
/// ```
#[allow(dead_code)] // used in tests
pub fn encode_query_result(result: &QueryResult) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);

    // MsgResult [4, result]
    // For BlockQuery (era-specific) results: [4, [result]]  (HFC success wrapper)
    // For QueryAnytime/QueryHardFork results: [4, result]   (no wrapper)
    enc.array(2).ok();
    enc.u32(4).ok(); // MsgResult tag

    // QueryVersion2 response encoding for BlockQuery:
    //
    // Top-level queries (outer tags 1/2/3: GetSystemStart/GetChainBlockNo/GetChainPoint):
    //   [4, toCBOR result]  — result directly, no HFC wrapping
    //
    // BlockQuery > QueryIfCurrent results (Shelley era queries):
    //   [4, [result]]  — EitherMismatch success wrapper (array(1))
    //   Haskell HFC: success = array(1)[result], mismatch = array(2)[era1, era2]
    //   Discriminator is array length, NOT a tag byte.
    //
    // BlockQuery > QueryAnytime results (GetCurrentEra, GetEraStart):
    //   [4, result]  — no EitherMismatch wrapping
    //
    // BlockQuery > QueryHardFork results (GetCurrentEra, GetInterpreter):
    //   [4, result]  — no EitherMismatch wrapping (raw word8 for era, encoded summary for history)
    let needs_either_mismatch = !matches!(
        result,
        // Top-level queries (no wrapping)
        QueryResult::SystemStart(_)
            | QueryResult::ChainBlockNo(_)
            | QueryResult::ChainPoint { .. }
            // BlockQuery > QueryAnytime results (no wrapping)
            | QueryResult::CurrentEra(_)
            // BlockQuery > QueryHardFork results (no wrapping)
            | QueryResult::HardForkCurrentEra(_)
            | QueryResult::EraStart(_)
            | QueryResult::EraHistory(_)
            // The `Left` branch of the HFC `Either`: array(2), not array(1)
            | QueryResult::EraMismatch { .. }
    );

    if needs_either_mismatch {
        // HFC EitherMismatch success: array(1) containing just the result.
        // Array length 1 = success, length 2 = era mismatch.
        //
        // NOTE: `LedgerTip` is a BlockQuery > QueryIfCurrent result and
        // therefore DOES take the HFC wrapper. Its absence from the exclusion
        // list above is intentional.
        enc.array(1).ok();
    }

    encode_query_result_value(&mut enc, result);

    buf
}

/// The HFC era name, as `singleEraName` reports it: `"Byron"` for the Byron
/// block (`ByronHFC.hs` L257) and `L.eraName @era` for every Shelley-based era
/// (`ShelleyHFC.hs` L255, cardano-ledger `Internal/Definition/Era.hs` L71-75).
pub(crate) fn hfc_era_name(era_index: u32) -> &'static str {
    match era_index {
        0 => "Byron",
        1 => "Shelley",
        2 => "Allegra",
        3 => "Mary",
        4 => "Alonzo",
        5 => "Babbage",
        6 => "Conway",
        7 => "Dijkstra",
        _ => "Unknown",
    }
}

/// Highest HFC era index this node knows (Dijkstra).
pub(crate) const MAX_HFC_ERA_INDEX: u32 = 7;

/// Encode `Left (MismatchEraInfo ..)` the way `encodeEitherMismatch` does
/// (ouroboros-consensus release-5.4.0.1
/// `HardFork/Combinator/Serialisation/Common.hs` L551-556):
///
/// ```haskell
/// (HardForkNodeToClientEnabled{}, Left (MismatchEraInfo err)) ->
///   mconcat [ Enc.encodeListLen 2
///           , encodeNS (hpure (fn encodeName)) era1
///           , encodeNS (hpure (fn (encodeName . getLedgerEraInfo))) era2 ]
/// ```
///
/// `encodeNS` is `array(2) [era index, payload]` and the payload is the era
/// name as a CBOR text string (`Serialise.encode . singleEraName`, L562-563).
/// `era1` is the QUERY's era, `era2` the LEDGER's (`mismatchToNS`). The same
/// shape carries an era-mismatched transaction in `encode_apply_tx_err`.
fn encode_era_mismatch(enc: &mut minicbor::Encoder<&mut Vec<u8>>, query_era: u32, ledger_era: u32) {
    enc.array(2).ok();
    for era in [query_era, ledger_era] {
        enc.array(2).ok();
        enc.u32(era).ok();
        enc.str(hfc_era_name(era)).ok();
    }
}

/// Encode a `QueryResult` as the MsgResult payload (no `[4, ...]` envelope).
///
/// Returns the result with proper HFC wrapping:
/// - BlockQuery QueryIfCurrent results: `[result]` (EitherMismatch success: array(1))
/// - Top-level / QueryAnytime / QueryHardFork results: `result` (no wrapping)
pub fn encode_query_result_payload(result: &QueryResult) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);

    let needs_either_mismatch = !matches!(
        result,
        QueryResult::SystemStart(_)
            | QueryResult::ChainBlockNo(_)
            | QueryResult::ChainPoint { .. }
            | QueryResult::CurrentEra(_)
            | QueryResult::HardForkCurrentEra(_)
            | QueryResult::EraStart(_)
            | QueryResult::EraHistory(_)
            | QueryResult::EraMismatch { .. }
    );

    if needs_either_mismatch {
        // HFC EitherMismatch success: array(1) containing just the result.
        // Array length 1 = success, length 2 = era mismatch.
        //
        // `LedgerTip` is a BlockQuery > QueryIfCurrent result and therefore
        // DOES take the HFC wrapper (see comment in `encode_query_result`).
        enc.array(1).ok();
    }

    encode_query_result_value(&mut enc, result);
    buf
}

/// A `Point`: `[slot, hash]`, or `[]` for the origin, whose `hash` is empty.
fn encode_tip_point(enc: &mut minicbor::Encoder<&mut Vec<u8>>, slot: u64, hash: &[u8]) {
    if hash.is_empty() {
        enc.array(0).ok();
    } else {
        enc.array(2).ok();
        enc.u64(slot).ok();
        enc.bytes(hash).ok();
    }
}

/// Encode just the query result value (no MsgResult wrapper, no HFC wrapper).
///
/// Used by `encode_query_result` for normal encoding and by `WrappedCbor` for
/// inner encoding (GetCBOR tag 9 wraps the inner result in `tag(24)`).
pub(crate) fn encode_query_result_value(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    result: &QueryResult,
) {
    match result {
        QueryResult::EpochNo(epoch) => {
            enc.u64(*epoch).ok();
        }
        QueryResult::LedgerTip { slot, hash } => {
            // GetLedgerTip (Shelley BlockQuery tag 0) result is a bare Point:
            //   [slot, hash], or [] at the origin
            //
            // This matches cardano-node 10.6.2 wire (captured 43-byte payload,
            // see issue #407):
            //   82 04 81 82 1a <slot4> 58 20 <hash32>
            //
            // The outer `array(1)` HFC EitherMismatch success wrapper is added
            // by `encode_query_result` because `LedgerTip` is not in the
            // top-level-query exclusion list.
            encode_tip_point(enc, *slot, hash);
        }
        QueryResult::CurrentEra(era) => {
            enc.u32(*era).ok();
        }
        QueryResult::SystemStart(time_str) => {
            // SystemStart is a UTCTime, encoded as [year, day_of_year, pico_of_day]
            // Parse the ISO 8601 date string and convert to ordinal date representation
            encode_system_start(enc, time_str);
        }
        QueryResult::ChainBlockNo(block_no) => {
            // WithOrigin encoding (generic Serialise):
            //   Origin = [0] (constructor 0)
            //   At blockNo = [1, blockNo] (constructor 1)
            match block_no {
                None => {
                    enc.array(1).ok();
                    enc.u8(0).ok();
                }
                Some(block_no) => {
                    enc.array(2).ok();
                    enc.u8(1).ok();
                    enc.u64(*block_no).ok();
                }
            }
        }
        QueryResult::ChainPoint { slot, hash } => {
            encode_tip_point(enc, *slot, hash);
        }
        QueryResult::ProtocolParams(pp, era) => {
            encode_era_pparams(enc, *era, pp);
        }
        QueryResult::GovState(gov) => {
            encode_gov_state(enc, gov);
        }
        QueryResult::DRepState(dreps) => {
            encode_drep_state(enc, dreps);
        }
        QueryResult::CommitteeState(committee, next_committee, filter) => {
            encode_committee_state(enc, committee, next_committee, filter);
        }
        QueryResult::UtxoByAddress(utxos, era) => {
            encode_utxo_by_address(enc, *era, utxos);
        }
        QueryResult::UtxoEncoded(wrapped) => {
            // Without the HFC wrapper, which is the first byte.
            enc.writer_mut().extend_from_slice(&wrapped[1..]);
        }
        QueryResult::StakeAddressInfo(addrs) => {
            encode_stake_address_info(enc, addrs);
        }
        QueryResult::StakeSnapshots(snapshots) => {
            encode_stake_snapshots(enc, snapshots);
        }
        QueryResult::StakePools(pool_ids) => {
            encode_stake_pools(enc, pool_ids);
        }
        QueryResult::PoolParams(params) => {
            encode_pool_params_map(enc, params);
        }
        QueryResult::PoolState {
            pool_params,
            future_pool_params,
            retiring,
            deposits,
        } => {
            encode_pool_state(enc, pool_params, future_pool_params, retiring, deposits);
        }
        QueryResult::AccountState { treasury, reserves } => {
            // Account state: [treasury, reserves]
            enc.array(2).ok();
            enc.u64(*treasury).ok();
            enc.u64(*reserves).ok();
        }
        QueryResult::GenesisConfig(gc) => {
            encode_genesis_config(enc, gc, false);
        }
        QueryResult::GenesisConfigV24(gc) => {
            encode_genesis_config(enc, gc, true);
        }
        QueryResult::StakePoolState {
            pools,
            with_delegators,
        } => {
            encode_queried_stake_pool_states(enc, pools, *with_delegators);
        }
        QueryResult::NonMyopicMemberRewards(rewards) => {
            // `NonMyopicMemberRewards (Map (Either Coin (Credential Staking)) (Map (KeyHash
            // StakePool) Coin))`, `GetNonMyopicMemberRewards -> toCBOR` (ouroboros-consensus
            // release-5.4.0.1 `Shelley/Ledger/Query.hs` L110-117, L899-901): cardano-binary's
            // `ToCBOR (Map k v)` is `encodeMapSkel`, a DEFINITE header at every size, so
            // unlike the `toEraCBOR` replies there is no 23-entry threshold here. Keys ascend
            // in `Either`'s order and are written as `ToCBOR (Either a b)` does
            // (`array(2) [0, coin]` / `array(2) [1, credential]`, cardano-binary
            // `ToCBOR.hs` L688-690), not as bare integers.
            let mut sorted: Vec<&_> = rewards.iter().collect();
            sorted.sort_by(|a, b| cmp_non_myopic_key(&a.key, &b.key));
            enc.map(sorted.len() as u64).ok();
            for entry in sorted {
                enc.array(2).ok();
                match &entry.key {
                    crate::node::n2c_query::types::NonMyopicKey::Coin(coin) => {
                        enc.u8(0).ok();
                        enc.u64(*coin).ok();
                    }
                    crate::node::n2c_query::types::NonMyopicKey::Credential(kind, hash) => {
                        enc.u8(1).ok();
                        enc.array(2).ok();
                        enc.u8(*kind).ok();
                        enc.bytes(hash).ok();
                    }
                }
                let mut pools: Vec<&(Vec<u8>, u64)> = entry.pool_rewards.iter().collect();
                pools.sort_by(|a, b| cmp_key_hash(&a.0, &b.0));
                enc.map(pools.len() as u64).ok();
                for (pool_id, reward) in pools {
                    enc.bytes(pool_id).ok();
                    enc.u64(*reward).ok();
                }
            }
        }
        QueryResult::Constitution {
            url,
            data_hash,
            script_hash,
        } => {
            encode_constitution(enc, url, data_hash, script_hash.as_deref());
        }
        QueryResult::StakeDelegDeposits(deposits) => {
            // Wire format: `Map (Credential Staking) Coin`, `encodeMap`.
            // Credential: [0|1, hash(28)]
            write_ledger_map(
                enc,
                deposits,
                |a, b| {
                    cmp_ledger_credential_parts(
                        a.credential_type,
                        &a.credential_hash,
                        b.credential_type,
                        &b.credential_hash,
                    )
                },
                |enc, entry| {
                    enc.array(2).ok();
                    enc.u8(entry.credential_type).ok();
                    enc.bytes(&entry.credential_hash).ok();
                    enc.u64(entry.deposit).ok();
                },
            );
        }
        QueryResult::DRepStakeDistr(entries) => {
            encode_drep_stake_distr(enc, entries);
        }
        QueryResult::FilteredVoteDelegatees(delegatees) => {
            encode_filtered_vote_delegatees(enc, delegatees);
        }
        QueryResult::DRepDelegations(delegations) => {
            encode_drep_delegations(enc, delegations);
        }
        QueryResult::EraHistory(summaries) => {
            encode_era_history(enc, summaries);
        }
        QueryResult::EraStart(start) => {
            // `encodeQueryAnytimeResult GetEraStart = encode`, i.e. `Serialise (Maybe Bound)`
            // (ouroboros-consensus release-5.4.0.1 `HardFork/Combinator/Ledger/Query.hs`
            // L571-572): `Nothing` = `array(0)`, `Just b` = `array(1) [b]`. Pinned to the golden
            // `Result_AnytimeShelley` (`81 84 1b.. 1903e8 0a 00`).
            match start {
                None => {
                    enc.array(0).ok();
                }
                Some(b) => {
                    enc.array(1).ok();
                    encode_bound(enc, b.time_pico, b.slot, b.epoch, b.next_peras_round);
                }
            }
        }
        QueryResult::WrappedCbor(inner) => {
            // GetCBOR (tag 9): encode the inner result value as CBOR, then wrap in tag(24).
            // The inner encoding must NOT include the MsgResult [4,...] or HFC wrappers —
            // those are already provided by the outer encode_query_result call.
            let mut inner_buf = Vec::new();
            let mut inner_enc = minicbor::Encoder::new(&mut inner_buf);
            encode_query_result_value(&mut inner_enc, inner);
            enc.tag(minicbor::data::Tag::new(24)).ok();
            enc.bytes(&inner_buf).ok();
        }
        QueryResult::DebugEpochState {
            treasury,
            reserves,
            snap_mark,
            snap_set,
            snap_go,
            snap_fee,
            gov,
            retiring,
            dreps,
            committee,
            gen_delegs,
            non_myopic,
            ledger_detail,
        } => {
            encode_debug_epoch_state(
                enc,
                *treasury,
                *reserves,
                snap_mark,
                snap_set,
                snap_go,
                *snap_fee,
                gov,
                retiring,
                dreps,
                committee,
                gen_delegs,
                non_myopic,
                ledger_detail,
            );
        }
        QueryResult::DebugNewEpochState {
            epoch,
            blocks_made_prev,
            blocks_made_cur,
            treasury,
            reserves,
            snap_mark,
            snap_set,
            snap_go,
            snap_fee,
            gov,
            retiring,
            dreps,
            committee,
            gen_delegs,
            non_myopic,
            possible_reward_update,
            ledger_detail,
        } => {
            encode_debug_new_epoch_state(
                enc,
                *epoch,
                blocks_made_prev,
                blocks_made_cur,
                *treasury,
                *reserves,
                snap_mark,
                snap_set,
                snap_go,
                *snap_fee,
                gov,
                retiring,
                dreps,
                committee,
                gen_delegs,
                non_myopic,
                possible_reward_update,
                ledger_detail,
            );
        }
        QueryResult::DebugChainDepState {
            last_slot,
            last_slot_is_origin,
            ocert_counters,
            evolving_nonce,
            candidate_nonce,
            epoch_nonce,
            previous_epoch_nonce,
            lab_nonce,
            last_epoch_block_nonce,
            leios,
        } => {
            encode_debug_chain_dep_state(
                enc,
                *last_slot,
                *last_slot_is_origin,
                ocert_counters,
                evolving_nonce,
                candidate_nonce,
                epoch_nonce,
                previous_epoch_nonce,
                lab_nonce,
                last_epoch_block_nonce,
                leios.as_ref(),
            );
        }
        // GetRewardProvenance (tag 14) has no arm: the variant is gone. It used to
        // emit `array(4)` where Haskell's `SL.RewardProvenance` is a 16-field
        // `Rec`, making the reply undecodable. `handle_reward_provenance` now
        // returns an explicit error instead.
        QueryResult::RewardInfoPools(params, pools) => {
            encode_reward_info_pools(enc, params, pools);
        }
        QueryResult::EraMismatch {
            query_era,
            ledger_era,
        } => {
            encode_era_mismatch(enc, *query_era, *ledger_era);
        }
        QueryResult::HardForkCurrentEra(era) => {
            // QueryHardFork GetCurrentEra result: EraIndex as raw word8
            enc.u8(*era as u8).ok();
        }
        QueryResult::Proposals(proposals) => {
            // GetProposals result: `Seq (GovActionState era)`, encoded by
            // `encodeSeq` = `variableListLenEncoding` (cardano-ledger-binary
            // rev 95b369053fd3, `Encoding/Encoder.hs` L512-514, L464-467):
            // definite up to 23 elements, `9f .. ff` above. No set tag.
            let indef = open_variable_array(enc, proposals.len());
            for p in proposals {
                encode_gov_action_state(enc, p);
            }
            close_if_indefinite(enc, indef);
        }
        QueryResult::RatifyState {
            gov,
            enacted,
            expired,
            delayed,
        } => {
            encode_ratify_state(enc, gov, enacted, expired, *delayed);
        }
        QueryResult::FuturePParamsResult(payload) => {
            // GetFuturePParams (tag 33) result: Maybe PParams, via Haskell's
            // generic `encodeMaybe`: `array(0)` for Nothing, `array(1)[pp]`
            // for `Just pp` — oracle-verified against
            // `Ouroboros.Consensus.Shelley.Ledger.Query.queryFuturePParams`.
            // NOT the 3-way FuturePParams sum tag used inside GetGovState.
            match payload {
                None => {
                    enc.array(0).ok();
                }
                Some(pp) => {
                    enc.array(1).ok();
                    encode_protocol_params_cbor(enc, pp);
                }
            }
        }
        QueryResult::PoolDistr2 {
            pools,
            total_active_stake,
        } => {
            encode_pool_distr2(enc, pools, *total_active_stake);
        }
        QueryResult::LeiosCommittee { current, future } => {
            encode_leios_committee(enc, current, future);
        }
        QueryResult::StakeDistribution2 {
            pools,
            total_active_stake,
        } => {
            encode_stake_distribution2(enc, pools, *total_active_stake);
        }
        QueryResult::MaxMajorProtocolVersion(v) => {
            // Plain integer
            enc.u32(*v).ok();
        }
        QueryResult::LedgerPeerSnapshot {
            point,
            network_magic,
            pools,
        } => encode_ledger_peer_snapshot(enc, point, *network_magic, pools),
        QueryResult::StakePoolDefaultVote(vote) => {
            // Bare word8: 0=DefaultNo, 1=DefaultAbstain, 2=DefaultNoConfidence
            enc.u8(*vote).ok();
        }
        QueryResult::SPOStakeDistr(entries) => {
            // `Map (KeyHash StakePool) Coin`, `encodeMap`.
            write_ledger_map(
                enc,
                entries,
                |a, b| cmp_key_hash(&a.0, &b.0),
                |enc, (pool_id, stake)| {
                    enc.bytes(pool_id).ok();
                    enc.u64(*stake).ok();
                },
            );
        }
        QueryResult::Error(msg) => {
            enc.str(msg).ok();
        }
    }
}

// ─── UTxO encoding ───────────────────────────────────────────────────────────

/// Encode a UTxO output as the `TxOut` of `era`, the era of the ledger answering the query
/// (`GetUTxOByAddress{} -> toCBOR`, ouroboros-consensus release-5.4.0.1
/// `Shelley/Ledger/Query.hs` L903-904, L912). cardano-ledger rev 95b369053fd3:
///
/// * Shelley, Allegra, Mary, `EncCBOR (ShelleyTxOut era)` (`Shelley/TxOut.hs` L153-157):
///   `encodeListLen 2 <> encCBOR addr <> encCBOR coin`, always `[address, value]`; the
///   value is a bare `Coin` in Shelley and Allegra and a `MaryValue` in Mary.
/// * Alonzo, `EncCBOR (AlonzoTxOut era)` (`Alonzo/TxOut.hs` L378-388): `TxOutCompact` is
///   `[address, value]` and `TxOutCompactDH` is `[address, value, datum_hash]`; Alonzo has
///   no map form.
/// * Babbage and later, as below.
///
/// An output with a field its era's `TxOut` lacks never reaches here: `utxo::utxo_reply`
/// refuses the whole reply first.
///
/// Babbage and later, Haskell's `EncCBOR (BabbageTxOut era)`
/// (cardano-ledger rev 95b369053fd3 `eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs`
/// L514-519):
///
/// * no datum and no reference script: `[address, value]`;
/// * a datum hash and no reference script: `[address, value, datum_hash]`;
/// * otherwise the map `{0: address, 1: value, 2?: datum_option, 3?: script_ref}`
///   (`encodeTxOut`, `TxOut.hs:581-596`).
///
/// The envelope depends only on the output's contents, never on how it was
/// written on the wire: Haskell stores the decoded output and re-encodes it.
/// The inline datum and a native reference script keep their original bytes,
/// as Haskell's `BinaryData` and `MemoBytes` do.
///
/// Value: `coin` (integer) or `[coin, {policy_id -> {asset_name -> quantity}}]`.
/// Key 3 is `tag(24) bstr(encode_script_ref(sr))`, the Babbage/Conway CDDL
/// `3 => #6.24(bytes .cbor script)`.
pub(crate) fn encode_utxo_output(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    era: ShelleyBasedEra,
    utxo: &UtxoSnapshot,
) {
    match era {
        ShelleyBasedEra::Shelley | ShelleyBasedEra::Allegra => {
            // `TxOutCompact addr coin`: the value is a `Coin`.
            enc.array(2).ok();
            enc.bytes(&utxo.address_bytes).ok();
            enc.u64(utxo.lovelace).ok();
            return;
        }
        ShelleyBasedEra::Mary => {
            // `TxOutCompact addr value`: the value is a `MaryValue`.
            enc.array(2).ok();
            enc.bytes(&utxo.address_bytes).ok();
            encode_utxo_value(enc, utxo);
            return;
        }
        ShelleyBasedEra::Alonzo => {
            // `TxOutCompact` / `TxOutCompactDH`.
            enc.array(2 + utxo.datum_hash.is_some() as u64).ok();
            enc.bytes(&utxo.address_bytes).ok();
            encode_utxo_value(enc, utxo);
            if let Some(ref datum_hash) = utxo.datum_hash {
                enc.bytes(datum_hash).ok();
            }
            return;
        }
        ShelleyBasedEra::Babbage | ShelleyBasedEra::Conway | ShelleyBasedEra::Dijkstra => {}
    }
    let has_script_ref = utxo.script_ref.is_some();
    if !has_script_ref && utxo.inline_datum.is_none() {
        // `TxOutCompact` / `TxOutCompactDH`: a definite array.
        enc.array(2 + utxo.datum_hash.is_some() as u64).ok();
        enc.bytes(&utxo.address_bytes).ok();
        encode_utxo_value(enc, utxo);
        if let Some(ref datum_hash) = utxo.datum_hash {
            enc.bytes(datum_hash).ok();
        }
        return;
    }

    let has_datum = utxo.datum_hash.is_some() || utxo.inline_datum.is_some();
    let field_count = 2 + has_datum as u64 + has_script_ref as u64;
    enc.map(field_count).ok();

    // 0: address (raw bytes)
    enc.u32(0).ok();
    enc.bytes(&utxo.address_bytes).ok();

    // 1: value
    enc.u32(1).ok();
    encode_utxo_value(enc, utxo);

    // 2: datum_option
    //
    // Per Conway CDDL:
    //     datum_option = [0, $hash32]     ; hashed datum (legacy)
    //                  // [1, data]       ; inline datum
    //     data         = #6.24(bytes .cbor data)
    //
    // The discriminator is the leading integer: 0 = hashed, 1 = inline.
    // Inline datums are CBOR-tag-24-wrapped to indicate "embedded CBOR
    // datum bytes" — cardano-cli's auto-balance evaluator unwraps this
    // when constructing the `ScriptContext.txInfoOutputs` datum field.
    // Hashed datums are mutually exclusive with inline; only one can be
    // present.
    if let Some(ref inline_datum) = utxo.inline_datum {
        enc.u32(2).ok();
        enc.array(2).ok();
        enc.u32(1).ok();
        enc.tag(minicbor::data::Tag::new(24)).ok();
        enc.bytes(inline_datum).ok();
    } else if let Some(ref datum_hash) = utxo.datum_hash {
        enc.u32(2).ok();
        // DatumOption::Hash variant: [0, datum_hash]
        enc.array(2).ok();
        enc.u32(0).ok();
        enc.bytes(datum_hash).ok();
    }

    // 3: script_ref (if present)
    // Wire: 3 => tag(24) bstr(<encode_script_ref bytes>)
    // This is the Babbage/Conway CDDL `script_ref = #6.24(bytes .cbor script)`.
    // `encode_script_ref` returns `array(2)[variant_tag, script_bytes]`.
    if let Some(ref script_ref) = utxo.script_ref {
        enc.u32(3).ok();
        enc.tag(minicbor::data::Tag::new(24)).ok();
        let script_cbor = dugite_serialization::encode_script_ref(script_ref);
        enc.bytes(&script_cbor).ok();
    }
}

/// An output's value, written by the serialization crate's `encode_value`: `coin`, or
/// `[coin, {policy_id -> {asset_name -> quantity}}]`.  Haskell's `EncCBOR MaryValue` writes
/// the multi-asset as `Map PolicyID (Map AssetName Integer)` through `encodeMap` (cardano-ledger
/// f649f975 `eras/mary/impl/src/Cardano/Ledger/Mary/Value.hs:155-156`, `:342-350`), so both
/// levels are in ascending key order and switch to the indefinite form above 23 entries
/// (`libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Encoding/Encoder.hs:397-407`,
/// `:430-444`).
fn encode_utxo_value(enc: &mut minicbor::Encoder<&mut Vec<u8>>, utxo: &UtxoSnapshot) {
    let mut multi_asset = dugite_primitives::value::MultiAsset::new();
    for (policy_id, assets) in &utxo.multi_asset {
        // A snapshot is built from a `TransactionOutput`, whose policy ids are `Hash28`.
        let policy = dugite_primitives::hash::Hash28::try_from(policy_id.as_slice())
            .expect("a UTxO snapshot's policy id is 28 bytes");
        let entry = multi_asset.entry(policy).or_default();
        for (asset_name, quantity) in assets {
            entry.insert(
                dugite_primitives::value::AssetName(asset_name.clone()),
                *quantity,
            );
        }
    }
    let value = dugite_primitives::value::Value {
        coin: dugite_primitives::value::Lovelace(utxo.lovelace),
        multi_asset,
    };
    enc.writer_mut()
        .extend_from_slice(&dugite_serialization::encode_value(&value));
}

/// Haskell's `encodeMap` threshold: a map of more than this many entries is written in the
/// indefinite form (`Encoder.hs:440-444`, `lengthThreshold = 23`).
const ENCODE_MAP_DEFINITE_MAX: usize = 23;

/// A UTxO query result, `UTxO era` = `Map TxIn (TxOut era)` encoded with `encodeMap`
/// (`libs/cardano-ledger-core/src/Cardano/Ledger/State/UTxO.hs:92`, `:112`; `EncCBOR (Map k v)`,
/// `libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Encoding/EncCBOR.hs:315-316`):
/// entries in ascending `TxIn` order (`TxId`, then `TxIx`; `TxIn.hs:77-78`), and the
/// indefinite form above 23 entries.
///
/// `encodeMap` writes the indefinite form above 23 entries from protocol version 2 on
/// (`Encoder.hs` L391-407), so the map's framing is the same in every Shelley-based era;
/// only the outputs differ (`encode_utxo_output`).
fn encode_utxo_by_address(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    era: ShelleyBasedEra,
    utxos: &[UtxoSnapshot],
) {
    let mut sorted: Vec<&UtxoSnapshot> = utxos.iter().collect();
    sorted.sort_by(|a, b| {
        (a.tx_hash.as_slice(), a.output_index).cmp(&(b.tx_hash.as_slice(), b.output_index))
    });
    let indefinite = sorted.len() > ENCODE_MAP_DEFINITE_MAX;
    if indefinite {
        enc.begin_map().ok();
    } else {
        enc.map(sorted.len() as u64).ok();
    }
    for utxo in sorted {
        // Key: [tx_hash, index]
        enc.array(2).ok();
        enc.bytes(&utxo.tx_hash).ok();
        enc.u32(utxo.output_index).ok();

        // Value: re-encoded, as Haskell re-encodes the stored output; the wire
        // bytes the output arrived in are not what cardano-node answers with.
        encode_utxo_output(enc, era, utxo);
    }
    if indefinite {
        enc.end().ok();
    }
}

/// Writes a `UTxO era` reply one entry at a time, for a set too large to hold as a list
/// first: the same bytes as [`encode_utxo_by_address`] inside the HFC wrapper of a
/// successful `QueryIfCurrent` (`0x81`), which is what `encode_query_result_payload`
/// gives for `QueryResult::UtxoByAddress`.
///
/// The caller gives the entries in ascending `TxIn` order; they are not sorted here.
/// `encodeMap` writes a definite header up to 23 entries and the indefinite form above,
/// and the count is known only at the end: the map is opened as indefinite, and
/// [`Self::finish`] turns the one header byte into the definite one for a small map.
///
/// For a `GetCBOR` the map is the content of a byte string, whose length goes before it. So a
/// first writer only measures ([`Self::measuring`]), and the second one announces the length
/// and writes ([`Self::in_cbor`]). The second never writes more than that.
///
/// With `pieces`, what is written is given away there each time it reaches
/// [`REPLY_PIECE`], and [`Self::finish`] returns the rest. Giving away waits for the client.
pub(crate) struct UtxoMapWriter<'a> {
    /// What is written and not given away.
    buf: Vec<u8>,
    era: ShelleyBasedEra,
    entries: usize,
    /// How much of `buf` is before the map, and after something was given away, nothing.
    before_map: usize,
    /// How many bytes of the map were given away.
    given: u64,
    /// How long the map is, if that was announced.
    announced: Option<u64>,
    to: To<'a>,
}

/// Where a [`UtxoMapWriter`] gives what it has written.
enum To<'a> {
    /// It keeps everything.
    Buffer,
    Pieces(&'a tokio::sync::mpsc::Sender<Vec<u8>>),
    /// It only counts.
    Nobody,
}

/// Why a [`UtxoMapWriter`] takes no more entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotTaken {
    /// Nobody takes the pieces any more.
    ClientLeft,
    /// The map is not as long as it was announced.
    OtherLength,
}

impl<'a> UtxoMapWriter<'a> {
    pub(crate) fn new(
        era: ShelleyBasedEra,
        pieces: Option<&'a tokio::sync::mpsc::Sender<Vec<u8>>>,
    ) -> Self {
        Self::after(vec![0x81], era, pieces.map_or(To::Buffer, To::Pieces))
    }

    /// For [`Self::map_len`].
    pub(crate) fn measuring(era: ShelleyBasedEra) -> Self {
        Self::after(Vec::new(), era, To::Nobody)
    }

    /// The reply to `levels` of `GetCBOR`, one in another, around the query whose map is `len`
    /// bytes long: each answers `tag(24) bytes` with the answer of the next.
    pub(crate) fn in_cbor(
        levels: usize,
        len: u64,
        era: ShelleyBasedEra,
        pieces: Option<&'a tokio::sync::mpsc::Sender<Vec<u8>>>,
    ) -> Self {
        let mut heads = Vec::new();
        for _ in 0..levels {
            let mut head = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut head);
            enc.tag(minicbor::data::Tag::new(24)).ok();
            enc.bytes_len(len + heads.len() as u64).ok();
            heads.splice(0..0, head);
        }
        heads.insert(0, 0x81);
        let mut writer = Self::after(heads, era, pieces.map_or(To::Buffer, To::Pieces));
        writer.announced = Some(len);
        writer
    }

    fn after(mut before: Vec<u8>, era: ShelleyBasedEra, to: To<'a>) -> Self {
        let before_map = before.len();
        before.push(0xbf);
        UtxoMapWriter {
            buf: before,
            era,
            entries: 0,
            before_map,
            given: 0,
            announced: None,
            to,
        }
    }

    /// How long the map is that was written so far.
    fn written(&self) -> u64 {
        self.given + (self.buf.len() - self.before_map) as u64
    }

    /// The next entry, above every one before it in `TxIn` order.
    pub(crate) fn entry(&mut self, utxo: &UtxoSnapshot) -> Result<(), NotTaken> {
        let mut enc = minicbor::Encoder::new(&mut self.buf);
        enc.array(2).ok();
        enc.bytes(&utxo.tx_hash).ok();
        enc.u32(utxo.output_index).ok();
        encode_utxo_output(&mut enc, self.era, utxo);
        self.entries += 1;
        // The header byte is settled once the map is above the definite sizes.
        if self.buf.len() < REPLY_PIECE || self.entries <= ENCODE_MAP_DEFINITE_MAX {
            return Ok(());
        }
        if self.announced.is_some_and(|len| self.written() > len) {
            return Err(NotTaken::OtherLength);
        }
        match self.to {
            To::Buffer => return Ok(()),
            To::Nobody => {
                self.given = self.written();
                self.buf.clear();
            }
            To::Pieces(pieces) => {
                self.given = self.written();
                let next = Vec::with_capacity(REPLY_PIECE + REPLY_PIECE / 4);
                let piece = std::mem::replace(&mut self.buf, next);
                let sent = pieces.blocking_send(piece);
                sent.map_err(|_| NotTaken::ClientLeft)?;
            }
        }
        self.before_map = 0;
        Ok(())
    }

    fn end_map(&mut self) {
        if self.entries > ENCODE_MAP_DEFINITE_MAX {
            self.buf.push(0xff);
        } else {
            // A definite map of up to 23 entries has a one-byte header, `0xa0 + n`.
            self.buf[self.before_map] = 0xa0 + self.entries as u8;
        }
    }

    /// The length of the map with the entries so far.
    pub(crate) fn map_len(mut self) -> u64 {
        self.end_map();
        self.written()
    }

    /// The end of the reply, or all of it if nothing was given away.
    pub(crate) fn finish(mut self) -> Result<Vec<u8>, NotTaken> {
        self.end_map();
        match self.announced {
            Some(len) if len != self.written() => Err(NotTaken::OtherLength),
            _ => Ok(self.buf),
        }
    }
}

// ─── Protocol parameters encoding ────────────────────────────────────────────

/// `GetCurrentPParams`: `PParams era` in the shape of the era that answers.
///
/// cardano-ledger rev 95b369053fd3 `libs/cardano-ledger-core/src/Cardano/Ledger/Core/PParams.hs`
/// L204-209: every era writes its parameters the same way, one positional field per entry of
/// its own `eraPParams` list,
///
/// ```haskell
/// instance EraPParams era => EncCBOR (PParams era) where
///   encCBOR pp =
///     encodeListLen (fromIntegral (length (eraPParams @era)))
///       <> F.foldMap' toEnc (eraPParams @era)
///     where
///       toEnc PParam {ppLens} = encCBOR $ pp ^. ppLens
/// ```
///
/// so the arity and the order are the era's `eraPParams`: Shelley, Allegra and Mary share
/// `shelleyPParams` (17 fields), Alonzo has 24, Babbage 22 and Conway 31. Writing Conway's 31
/// fields for a pre-Conway ledger made every pre-Conway reply undecodable.
///
/// Dijkstra has Conway's 31 and 23 of its own ([`encode_protocol_params_cbor`]).
pub(crate) fn encode_era_pparams(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    era: ShelleyBasedEra,
    pp: &ProtocolParamsSnapshot,
) {
    match era {
        ShelleyBasedEra::Shelley | ShelleyBasedEra::Allegra | ShelleyBasedEra::Mary => {
            encode_shelley_era_pparams(enc, pp)
        }
        ShelleyBasedEra::Alonzo => encode_alonzo_pparams(enc, pp),
        ShelleyBasedEra::Babbage => encode_babbage_pparams(enc, pp),
        ShelleyBasedEra::Conway | ShelleyBasedEra::Dijkstra => encode_protocol_params_cbor(enc, pp),
    }
}

/// Shelley, Allegra and Mary `PParams`: `array(17)`.
///
/// cardano-ledger rev 95b369053fd3 `eras/shelley/impl/src/Cardano/Ledger/Shelley/PParams.hs`
/// L533-551 (`shelleyPParams`, the `eraPParams` of ShelleyEra at L203, of AllegraEra at
/// `eras/allegra/impl/src/Cardano/Ledger/Allegra/PParams.hs` L43 and of MaryEra at
/// `eras/mary/impl/src/Cardano/Ledger/Mary/PParams.hs` L50):
///
/// ```haskell
/// shelleyPParams =
///   [ ppTxFeePerByte, ppTxFeeFixed, ppMaxBBSize, ppMaxTxSize, ppMaxBHSize
///   , ppKeyDeposit, ppPoolDeposit, ppEMax, ppNOpt, ppA0, ppRho, ppTau
///   , ppD, ppExtraEntropy, ppProtocolVersion, ppMinUTxOValue, ppMinPoolCost ]
/// ```
///
/// `ProtVer` is one `array(2)` field (`deriving (EncCBOR) via (CBORGroup ProtVer)`,
/// `BaseTypes.hs` L212-214), not the two flat fields the pre-`eraPParams` encoder wrote.
fn encode_shelley_era_pparams(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pp: &ProtocolParamsSnapshot,
) {
    enc.array(17).ok();
    encode_pparams_head(enc, pp); // [0]..[11]
    encode_tagged_rational(enc, pp.d_num, pp.d_den); // [12] d
    encode_nonce(enc, pp.extra_entropy.as_deref()); // [13] extraEntropy
    encode_pparams_protocol_version(enc, pp); // [14]
    enc.u64(pp.min_utxo_value).ok(); // [15] minUTxOValue
    enc.u64(pp.min_pool_cost).ok(); // [16] minPoolCost
}

/// Alonzo `PParams`: `array(24)`.
///
/// cardano-ledger rev 95b369053fd3 `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/PParams.hs`
/// L343-368:
///
/// ```haskell
/// eraPParams =
///   [ ppTxFeePerByte, ppTxFeeFixed, ppMaxBBSize, ppMaxTxSize, ppMaxBHSize
///   , ppKeyDeposit, ppPoolDeposit, ppEMax, ppNOpt, ppA0, ppRho, ppTau
///   , ppD, ppExtraEntropy, ppProtocolVersion, ppMinPoolCost, ppCoinsPerUTxOWord
///   , ppCostModels, ppPrices, ppMaxTxExUnits, ppMaxBlockExUnits, ppMaxValSize
///   , ppCollateralPercentage, ppMaxCollateralInputs ]
/// ```
fn encode_alonzo_pparams(enc: &mut minicbor::Encoder<&mut Vec<u8>>, pp: &ProtocolParamsSnapshot) {
    enc.array(24).ok();
    encode_pparams_head(enc, pp); // [0]..[11]
    encode_tagged_rational(enc, pp.d_num, pp.d_den); // [12] d
    encode_nonce(enc, pp.extra_entropy.as_deref()); // [13] extraEntropy
    encode_pparams_protocol_version(enc, pp); // [14]
    enc.u64(pp.min_pool_cost).ok(); // [15] minPoolCost
    enc.u64(pp.coins_per_utxo_word).ok(); // [16] coinsPerUTxOWord
    encode_pparams_plutus(enc, pp); // [17]..[23]
}

/// Babbage `PParams`: `array(22)`.
///
/// cardano-ledger rev 95b369053fd3 `eras/babbage/impl/src/Cardano/Ledger/Babbage/PParams.hs`
/// L204-227:
///
/// ```haskell
/// eraPParams =
///   [ ppTxFeePerByte, ppTxFeeFixed, ppMaxBBSize, ppMaxTxSize, ppMaxBHSize
///   , ppKeyDeposit, ppPoolDeposit, ppEMax, ppNOpt, ppA0, ppRho, ppTau
///   , ppProtocolVersion, ppMinPoolCost, ppCoinsPerUTxOByte, ppCostModels, ppPrices
///   , ppMaxTxExUnits, ppMaxBlockExUnits, ppMaxValSize, ppCollateralPercentage
///   , ppMaxCollateralInputs ]
/// ```
///
/// The first 22 fields of Conway's `eraPParams`, in the same order.
fn encode_babbage_pparams(enc: &mut minicbor::Encoder<&mut Vec<u8>>, pp: &ProtocolParamsSnapshot) {
    enc.array(22).ok();
    encode_pparams_head(enc, pp); // [0]..[11]
    encode_pparams_protocol_version(enc, pp); // [12]
    enc.u64(pp.min_pool_cost).ok(); // [13] minPoolCost
    enc.u64(pp.ada_per_utxo_byte).ok(); // [14] coinsPerUTxOByte
    encode_pparams_plutus(enc, pp); // [15]..[21]
}

/// Fields [0]..[11], common to every Shelley-based era's `eraPParams`: `ppTxFeePerByte`,
/// `ppTxFeeFixed`, `ppMaxBBSize`, `ppMaxTxSize`, `ppMaxBHSize`, `ppKeyDeposit`,
/// `ppPoolDeposit`, `ppEMax`, `ppNOpt`, `ppA0`, `ppRho`, `ppTau`.
fn encode_pparams_head(enc: &mut minicbor::Encoder<&mut Vec<u8>>, pp: &ProtocolParamsSnapshot) {
    // [0] txFeePerByte (min_fee_a)
    enc.u64(pp.min_fee_a).ok();
    // [1] txFeeFixed (min_fee_b)
    enc.u64(pp.min_fee_b).ok();
    // [2] maxBlockBodySize
    enc.u64(pp.max_block_body_size).ok();
    // [3] maxTxSize
    enc.u64(pp.max_tx_size).ok();
    // [4] maxBlockHeaderSize
    enc.u64(pp.max_block_header_size).ok();
    // [5] keyDeposit
    enc.u64(pp.key_deposit).ok();
    // [6] poolDeposit
    enc.u64(pp.pool_deposit).ok();
    // [7] eMax
    enc.u64(pp.e_max).ok();
    // [8] nOpt
    enc.u64(pp.n_opt).ok();
    // [9] a0, [10] rho, [11] tau: `BoundedRatio`, `toCBOR (BoundedRatio u) =
    // Plain.encodeRatioWithTag toCBOR u` (`BaseTypes.hs` L381-385), i.e. tag(30)[n, d].
    encode_tagged_rational(enc, pp.a0_num, pp.a0_den);
    encode_tagged_rational(enc, pp.rho_num, pp.rho_den);
    encode_tagged_rational(enc, pp.tau_num, pp.tau_den);
}

/// `ppProtocolVersion` / `ppGovProtocolVersion`: `array(2)[major, minor]`
/// (`deriving (EncCBOR) via (CBORGroup ProtVer)`, `BaseTypes.hs` L212-214, L239-240).
fn encode_pparams_protocol_version(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pp: &ProtocolParamsSnapshot,
) {
    enc.array(2).ok();
    enc.u64(pp.protocol_version_major).ok();
    enc.u64(pp.protocol_version_minor).ok();
}

/// `EncCBOR Nonce` (`BaseTypes.hs` L575-577): `NeutralNonce` is `[0]`, `Nonce h` is
/// `[1, h]`.
fn encode_nonce(enc: &mut minicbor::Encoder<&mut Vec<u8>>, nonce: Option<&[u8]>) {
    match nonce {
        None => {
            enc.array(1).ok();
            enc.u8(0).ok();
        }
        Some(hash) => {
            enc.array(2).ok();
            enc.u8(1).ok();
            enc.bytes(hash).ok();
        }
    }
}

/// The seven Plutus fields Alonzo introduced, in the order every later era keeps them:
/// `ppCostModels`, `ppPrices`, `ppMaxTxExUnits`, `ppMaxBlockExUnits`, `ppMaxValSize`,
/// `ppCollateralPercentage`, `ppMaxCollateralInputs`.
fn encode_pparams_plutus(enc: &mut minicbor::Encoder<&mut Vec<u8>>, pp: &ProtocolParamsSnapshot) {
    // costModels — Haskell `EncCBOR CostModels` = `encCBOR . flattenCostModels`
    // (`Plutus/CostModels.hs` L548-549), a CBOR map keyed by ascending Word8 language:
    // {0: [v1], 1: [v2], 2: [v3], 3: [v4], <unknown keys ≥ 4>}.
    {
        let cm_count = pp.cost_models_v1.is_some() as u64
            + pp.cost_models_v2.is_some() as u64
            + pp.cost_models_v3.is_some() as u64
            + pp.cost_models_v4.is_some() as u64
            + pp.cost_models_unknown.len() as u64;
        // `Map Word8 [Int64]` through `EncCBOR (Map k v)` = `encodeMap`: definite up
        // to 23 languages, indefinite above (only reachable with unknown languages).
        let cm_indef = open_variable_map(enc, cm_count as usize);
        if let Some(ref v1) = pp.cost_models_v1 {
            enc.u32(0).ok();
            encode_cost_model(enc, v1);
        }
        if let Some(ref v2) = pp.cost_models_v2 {
            enc.u32(1).ok();
            encode_cost_model(enc, v2);
        }
        if let Some(ref v3) = pp.cost_models_v3 {
            enc.u32(2).ok();
            encode_cost_model(enc, v3);
        }
        // PlutusV4 (Dijkstra, key 3).
        if let Some(ref v4) = pp.cost_models_v4 {
            enc.u32(3).ok();
            encode_cost_model(enc, v4);
        }
        // #770: unknown-language entries (keys ≥ 4) in ascending key order.
        for (key, costs) in &pp.cost_models_unknown {
            enc.u32(u32::from(*key)).ok();
            encode_cost_model(enc, costs);
        }
        close_if_indefinite(enc, cm_indef);
    }

    // prices [mem_price, step_price] as tagged rationals
    // (`EncCBOR Prices`, `Plutus/ExUnits.hs` L232-233).
    enc.array(2).ok();
    encode_tagged_rational(enc, pp.execution_costs_mem_num, pp.execution_costs_mem_den);
    encode_tagged_rational(
        enc,
        pp.execution_costs_step_num,
        pp.execution_costs_step_den,
    );

    // maxTxExUnits [mem, steps] (`EncCBOR ExUnits`, `Plutus/ExUnits.hs` L205-206)
    enc.array(2).ok();
    enc.u64(pp.max_tx_ex_mem).ok();
    enc.u64(pp.max_tx_ex_steps).ok();

    // maxBlockExUnits [mem, steps]
    enc.array(2).ok();
    enc.u64(pp.max_block_ex_mem).ok();
    enc.u64(pp.max_block_ex_steps).ok();

    // maxValSize
    enc.u64(pp.max_val_size).ok();
    // collateralPercentage
    enc.u64(pp.collateral_percentage).ok();
    // maxCollateralInputs
    enc.u64(pp.max_collateral_inputs).ok();
}

/// Conway `PParams`: `array(31)`.
///
/// cardano-ledger rev 95b369053fd3 `eras/conway/impl/src/Cardano/Ledger/Conway/PParams.hs`
/// L863-895 (`eraPParams` of ConwayEra), one entry per `PParam` in this order:
///   [0] txFeePerByte,    [1] txFeeFixed,      [2] maxBBSize,
///   [3] maxTxSize,       [4] maxBHSize,       [5] keyDeposit,
///   [6] poolDeposit,     [7] eMax,            [8] nOpt,
///   [9] a0,              [10] rho,            [11] tau,
///   [12] protocolVersion = array(2)[major, minor] (`ppGovProtocolVersion`),
///   [13] minPoolCost,    [14] coinsPerUTxOByte, [15] costModels,
///   [16] prices,         [17] maxTxExUnits,   [18] maxBlockExUnits,
///   [19] maxValSize,     [20] collateralPct,  [21] maxCollateralInputs,
///   [22] poolVotingThresholds(5),
///   [23] drepVotingThresholds(10),
///   [24] committeeMinSize, [25] committeeMaxTermLength,
///   [26] govActionLifetime, [27] govActionDeposit,
///   [28] drepDeposit,    [29] drepActivity,
///   [30] minFeeRefScriptCostPerByte,
///   [31]..[53] Dijkstra's own, in a Dijkstra ledger
pub(crate) fn encode_protocol_params_cbor(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pp: &ProtocolParamsSnapshot,
) {
    enc.array(
        31 + pp
            .dijkstra
            .as_ref()
            .map_or(0, |_| DIJKSTRA_PARAM_COUNT as u64),
    )
    .ok();
    encode_pparams_head(enc, pp); // [0]..[11]
    encode_pparams_protocol_version(enc, pp); // [12]
    enc.u64(pp.min_pool_cost).ok(); // [13] minPoolCost
    enc.u64(pp.ada_per_utxo_byte).ok(); // [14] coinsPerUTxOByte
    encode_pparams_plutus(enc, pp); // [15]..[21]

    // [22] poolVotingThresholds (5 tagged rationals)
    enc.array(5).ok();
    encode_tagged_rational(
        enc,
        pp.pvt_motion_no_confidence_num,
        pp.pvt_motion_no_confidence_den,
    );
    encode_tagged_rational(
        enc,
        pp.pvt_committee_normal_num,
        pp.pvt_committee_normal_den,
    );
    encode_tagged_rational(
        enc,
        pp.pvt_committee_no_confidence_num,
        pp.pvt_committee_no_confidence_den,
    );
    encode_tagged_rational(enc, pp.pvt_hard_fork_num, pp.pvt_hard_fork_den);
    encode_tagged_rational(
        enc,
        pp.pvt_pp_security_group_num,
        pp.pvt_pp_security_group_den,
    );

    // [23] drepVotingThresholds (10 tagged rationals)
    enc.array(10).ok();
    encode_tagged_rational(enc, pp.dvt_no_confidence_num, pp.dvt_no_confidence_den);
    encode_tagged_rational(
        enc,
        pp.dvt_committee_normal_num,
        pp.dvt_committee_normal_den,
    );
    encode_tagged_rational(
        enc,
        pp.dvt_committee_no_confidence_num,
        pp.dvt_committee_no_confidence_den,
    );
    encode_tagged_rational(enc, pp.dvt_constitution_num, pp.dvt_constitution_den);
    encode_tagged_rational(enc, pp.dvt_hard_fork_num, pp.dvt_hard_fork_den);
    encode_tagged_rational(
        enc,
        pp.dvt_pp_network_group_num,
        pp.dvt_pp_network_group_den,
    );
    encode_tagged_rational(
        enc,
        pp.dvt_pp_economic_group_num,
        pp.dvt_pp_economic_group_den,
    );
    encode_tagged_rational(
        enc,
        pp.dvt_pp_technical_group_num,
        pp.dvt_pp_technical_group_den,
    );
    encode_tagged_rational(enc, pp.dvt_pp_gov_group_num, pp.dvt_pp_gov_group_den);
    encode_tagged_rational(
        enc,
        pp.dvt_treasury_withdrawal_num,
        pp.dvt_treasury_withdrawal_den,
    );

    // [24] committeeMinSize
    enc.u64(pp.committee_min_size).ok();
    // [25] committeeMaxTermLength
    enc.u64(pp.committee_max_term_length).ok();
    // [26] govActionLifetime
    enc.u64(pp.gov_action_lifetime).ok();
    // [27] govActionDeposit
    enc.u64(pp.gov_action_deposit).ok();
    // [28] drepDeposit
    enc.u64(pp.drep_deposit).ok();
    // [29] drepActivity
    enc.u64(pp.drep_activity).ok();

    // [30] minFeeRefScriptCostPerByte (NonNegativeInterval, tagged rational)
    encode_tagged_rational(
        enc,
        pp.min_fee_ref_script_cost_per_byte_num,
        pp.min_fee_ref_script_cost_per_byte_den,
    );
    if let Some(dijkstra) = &pp.dijkstra {
        // [31]..[53], cardano-ledger 12.0.1 `Dijkstra/PParams.hs` (`eraPParams @DijkstraEra`)
        enc.writer_mut()
            .extend(dugite_serialization::encode::encode_dijkstra_pparams_tail(
                dijkstra,
            ));
    }
}

/// Helper to encode a tagged rational number: `tag(30)[numerator, denominator]`
/// Encode a stake fraction the way Haskell's `Rational` reaches the wire.
///
/// `individualPoolStake` is a genuine `Data.Ratio.Ratio Integer`, and `%`
/// always reduces via gcd, so cardano-node emits the fraction in lowest terms.
/// Emitting `stake/total` unreduced produces a numerically equal but
/// byte-different response (#905).
pub(crate) fn encode_reduced_rational(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    num: u64,
    den: impl Into<u128>,
) {
    let (num, den) = reduced(num, den.into());
    enc.tag(minicbor::data::Tag::new(30)).ok();
    enc.array(2).ok();
    enc.u64(num).ok();
    encode_coin(enc, den as i128);
}

/// `num % den` in lowest terms, and `0 % 1` without a denominator.
pub(crate) fn reduced(num: u64, den: u128) -> (u64, u128) {
    if den == 0 {
        return (0, 1);
    }
    let (mut a, mut b) = (u128::from(num), den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    // The divisor is not above `num`, or `num` is 0 and it is `den`.
    ((u128::from(num) / a) as u64, den / a)
}

pub(crate) fn encode_tagged_rational(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    num: u64,
    den: u64,
) {
    enc.tag(minicbor::data::Tag::new(30)).ok();
    enc.array(2).ok();
    enc.u64(num).ok();
    enc.u64(den).ok();
}

// ─── Pool encoding ────────────────────────────────────────────────────────────

/// Encode a `Map<pool_hash(28), PoolParams>` for pool state queries.
pub(crate) fn encode_pool_params_map(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    params: &[crate::node::n2c_query::types::PoolParamsSnapshot],
) {
    // `Map (KeyHash StakePool) StakePoolParams`, `encodeMap`.
    write_ledger_map(
        enc,
        params,
        |a, b| cmp_key_hash(&a.pool_id, &b.pool_id),
        encode_pool_params_entry,
    );
}

fn encode_pool_params_entry(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pool: &crate::node::n2c_query::types::PoolParamsSnapshot,
) {
    enc.bytes(&pool.pool_id).ok();
    encode_pool_params(enc, pool);
}

/// The account of a pool as `spsAccountId` has it, a credential: bit 4 of the address's header is
/// the kind of credential (`0xe0` key, `0xf0` script).
fn encode_account_id(enc: &mut minicbor::Encoder<&mut Vec<u8>>, reward_account: &[u8]) {
    let script = reward_account.first().is_some_and(|h| h & 0x10 != 0);
    enc.array(2).ok();
    enc.u8(u8::from(script)).ok();
    enc.bytes(reward_account.get(1..).unwrap_or(&[])).ok();
}

fn encode_owners_and_relays(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pool: &crate::node::n2c_query::types::PoolParamsSnapshot,
) {
    // owners as tag(258) set — sorted for canonical CBOR
    let mut sorted_owners = pool.owners.clone();
    sorted_owners.sort();
    let owners_indef = open_tagged_set(enc, sorted_owners.len());
    for owner in &sorted_owners {
        enc.bytes(owner).ok();
    }
    close_if_indefinite(enc, owners_indef);
    // relays: `StrictSeq StakePoolRelay`, written by `encCBOR (sppRelays ..)`
    // (`State/StakePool.hs` L724) = `encodeStrictSeq` = `encodeSeq`
    // (`Encoder.hs` L512-518): definite up to 23 relays, indefinite above.
    let relays_indef = open_variable_array(enc, pool.relays.len());
    for relay in &pool.relays {
        encode_relay_cbor(enc, relay);
    }
    close_if_indefinite(enc, relays_indef);
}

/// `StakePoolParams`.
fn encode_pool_params(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pool: &crate::node::n2c_query::types::PoolParamsSnapshot,
) {
    // `withStakePoolParamsFlatEncoding` (cardano-ledger 12.0.1 `State/StakePool.hs` L789-806):
    // the key is written if there is one. The parameters of an active pool have none, its state
    // no longer has the proof of possession (`stakePoolStateToStakePoolParams`, L360-366).
    let bls_key = match &pool.bls_key {
        Some(RegisteredBlsKey::Future(key)) => Some(key),
        Some(RegisteredBlsKey::Active { .. }) | None => None,
    };
    enc.array(if bls_key.is_some() { 10 } else { 9 }).ok();
    enc.bytes(&pool.pool_id).ok(); // operator
    enc.bytes(&pool.vrf_keyhash).ok();
    if let Some(key) = &bls_key {
        enc.array(2).ok();
        enc.bytes(&key.public_key).ok();
        enc.bytes(&key.possession_proof).ok();
    }
    enc.u64(pool.pledge).ok();
    enc.u64(pool.cost).ok();
    encode_tagged_rational(enc, pool.margin_num, pool.margin_den);
    enc.bytes(&pool.reward_account).ok();
    encode_owners_and_relays(enc, pool);
    // metadata
    if let (Some(url), Some(hash)) = (&pool.metadata_url, &pool.metadata_hash) {
        enc.array(2).ok();
        enc.str(url).ok();
        enc.bytes(hash).ok();
    } else {
        enc.null().ok();
    }
}

/// `StrictMaybe BlsKeyState`: `array(0)`, or `array(1)[array(2)[public key, epoch]]`
/// (cardano-ledger 12.0.1 `State/StakePool.hs` L611-616).
fn encode_bls_key_state(enc: &mut minicbor::Encoder<&mut Vec<u8>>, key: &Option<RegisteredBlsKey>) {
    match key {
        Some(RegisteredBlsKey::Active {
            public_key,
            registered_in,
        }) => {
            enc.array(1).ok();
            enc.array(2).ok();
            enc.bytes(public_key).ok();
            enc.u64(registered_in.0).ok();
        }
        // Only parameters that wait for the epoch boundary have the other form.
        Some(RegisteredBlsKey::Future(_)) | None => {
            enc.array(0).ok();
        }
    }
}

/// `StrictMaybe` of a public key, for a seat of the Leios committee.
fn encode_seat_key(enc: &mut minicbor::Encoder<&mut Vec<u8>>, seat: &LeiosSeat) {
    match &seat.public_key {
        Some(key) => {
            enc.array(1).ok();
            enc.bytes(key).ok();
        }
        None => {
            enc.array(0).ok();
        }
    }
}

/// `LeiosCommittee` of the `set` snapshot: its seats in order, `array(2)[weight, key]` each. It is
/// encoded as a list (`encCBOR . VStrict.toList`, cardano-ledger 12.0.1 `Encoding/EncCBOR.hs`
/// L504-505), which has an indefinite length above 23 seats (`encodeList`, `Encoder.hs` L499-508).
fn encode_leios_seats(enc: &mut minicbor::Encoder<&mut Vec<u8>>, seats: &[LeiosSeat]) {
    let indefinite = open_variable_array(enc, seats.len());
    for seat in seats {
        enc.array(2).ok();
        encode_reduced_rational(enc, seat.stake.0, seat.total_active_stake);
        encode_seat_key(enc, seat);
    }
    close_if_indefinite(enc, indefinite);
}

/// `QueryResultLeiosCommittee`: `array(2)[current, StrictMaybe future]`, a seat being
/// `array(3)[weight, key, pool]` (cardano-ledger 12.0.1 `Api/State/Query.hs` L1031-1103). The
/// future committee is always there.
fn encode_leios_committee(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    current: &[LeiosSeat],
    future: &[LeiosSeat],
) {
    let seats = |enc: &mut minicbor::Encoder<&mut Vec<u8>>, seats: &[LeiosSeat]| {
        enc.array(seats.len() as u64).ok();
        for seat in seats {
            enc.array(3).ok();
            encode_reduced_rational(enc, seat.stake.0, seat.total_active_stake);
            encode_seat_key(enc, seat);
            enc.bytes(seat.pool.as_ref()).ok();
        }
    };
    enc.array(2).ok();
    seats(enc, current);
    enc.array(1).ok();
    seats(enc, future);
}

fn encode_pool_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pool_params: &[crate::node::n2c_query::types::PoolParamsSnapshot],
    future_pool_params: &[crate::node::n2c_query::types::PoolParamsSnapshot],
    retiring: &[(Vec<u8>, u64)],
    deposits: &[(Vec<u8>, u64)],
) {
    // QueryPoolStateResult: array(4) [poolParams, futurePoolParams, retiring, deposits]
    enc.array(4).ok();
    // Map 0: current pool params
    encode_pool_params_map(enc, pool_params);
    // Map 1: future pool params
    encode_pool_params_map(enc, future_pool_params);
    // Map 2: retiring pools -> epoch
    encode_pool_id_u64_map(enc, retiring);
    // Map 3: deposits
    encode_pool_id_u64_map(enc, deposits);
}

/// `Map (KeyHash StakePool) Word64-ish` (retiring epoch, deposit, blocks made,
/// stake): `encodeMap`, ascending pool id.
fn encode_pool_id_u64_map(enc: &mut minicbor::Encoder<&mut Vec<u8>>, entries: &[(Vec<u8>, u64)]) {
    write_ledger_map(
        enc,
        entries,
        |a, b| cmp_key_hash(&a.0, &b.0),
        |enc, (pool_id, value)| {
            enc.bytes(pool_id).ok();
            enc.u64(*value).ok();
        },
    );
}

/// `GetStakeDistribution2` (tag 37) — `poolsByTotalStakeFraction`.
///
/// Wire-identical to `encode_pool_distr2` but a different computation, and the
/// two must not be merged back together (#964).
///
///   poolsByTotalStakeFraction globals nes = PoolDistr poolsByTotalStake totalActiveStake
///     where stakeRatio  = totalActiveStake %? getTotalStake globals nes
///           poolsByTotalStake = Map.map (\(IndividualPoolStake s c vrf) ->
///                                 IndividualPoolStake (s * stakeRatio) c vrf) ...
///
/// `s` is already `stake / activeStake`, so `s * (activeStake / circulation)`
/// is `stake / circulation` — which is what #905 established and what this
/// encoder writes. `individualTotalPoolStake` and `pdTotalActiveStake` are NOT
/// rescaled; only the ratio is. `currentSnapshot` is built from the LIVE
/// instant stake, so `stake_pools` (live) is the right source here.
///
/// The pools are those of `calculatePoolDistr`: every registered pool with a
/// delegator, at ratio 0 when its delegators hold nothing.
fn encode_stake_distribution2(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pools: &[crate::node::n2c_query::types::StakePoolSnapshot],
    total_active_stake: u128,
) {
    enc.array(2).ok();
    let included: Vec<_> = pools.iter().filter(|p| p.delegator_count > 0).collect();
    // `unPoolDistr :: Map (KeyHash StakePool) IndividualPoolStake`, `encodeMap`.
    write_ledger_map(
        enc,
        &included,
        |a, b| cmp_key_hash(&a.pool_id, &b.pool_id),
        |enc, pool| {
            enc.bytes(&pool.pool_id).ok();
            // `IndividualPoolStake`: the key is written if there is one (cardano-ledger 12.0.1
            // `State/PoolDistr.hs` L86-98).
            enc.array(if pool.bls_key.is_some() { 4 } else { 3 }).ok();
            encode_reduced_rational(enc, pool.stake, pool.total_circulation);
            enc.u64(pool.stake).ok();
            enc.bytes(&pool.vrf_keyhash).ok();
            if pool.bls_key.is_some() {
                encode_bls_key_state(enc, &pool.bls_key);
            }
        },
    );
    encode_coin(enc, total_active_stake as i128);
}

fn encode_pool_distr2(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pools: &[crate::node::n2c_query::types::PoolDistrEntry],
    total_active_stake: u128,
) {
    // SL.PoolDistr: array(2)[pool_map, total_active_stake]
    // Each pool entry: array(3)[stake_rational, compact_lovelace, vrf_hash]
    enc.array(2).ok();
    //
    // #964: the ratio is `spssStakeRatio = spssStake / ssTotalActiveStake` of
    // the `set` snapshot, with NO rescale.
    //
    //   calculatePoolDistr' includeHash (SnapShot _ activeStake stakePoolSnapShot) =
    //     ... IndividualPoolStake { individualPoolStake = spssStakeRatio spss, ... }
    //     ... pdTotalActiveStake = activeStake
    //
    // This used to divide by TOTAL CIRCULATION, citing the
    // `GetStakeDistribution` arm. That citation is real but belongs to a
    // *different* function: `poolsByTotalStakeFraction` (tag 37) computes
    // `calculatePoolDistr` and then rescales every ratio by
    // `totalActiveStake / circulation`, which is #905. `calculatePoolDistr'`
    // (tag 36) performs no such rescale.
    //
    // Since circulation ≫ active stake, the wrong denominator shrank σ by that
    // whole factor — and `cardano-cli query leadership-schedule` reads σ
    // straight out of this answer, so a pool was told it led roughly half the
    // slots cardano-node said it led.
    //
    // `guard (spssNumDelegators spss > 0)` drops pools with NO DELEGATORS, not
    // pools with no stake: a pool with delegators whose stake is zero stays in
    // the map at ratio 0.
    let included: Vec<_> = pools.iter().filter(|p| p.delegator_count > 0).collect();
    // `unPoolDistr :: Map (KeyHash StakePool) IndividualPoolStake`, `encodeMap`.
    write_ledger_map(
        enc,
        &included,
        |a, b| cmp_key_hash(&a.pool_id, &b.pool_id),
        |enc, pool| {
            enc.bytes(&pool.pool_id).ok();
            // `QueryResultIndividualPoolStake`: from protocol version 12 on the key has its place
            // whether there is one or not (cardano-ledger 12.0.1 `Api/State/Query.hs` L968-979).
            enc.array(if pool.bls_key.is_some() { 4 } else { 3 }).ok();
            encode_reduced_rational(enc, pool.stake, total_active_stake.max(1));
            // `individualTotalPoolStake` — the pool's absolute stake.
            enc.u64(pool.stake).ok();
            // `individualPoolStakeVrf`.
            enc.bytes(&pool.vrf_keyhash).ok();
            if let Some(key) = &pool.bls_key {
                encode_bls_key_state(enc, key);
            }
        },
    );
    // `pdTotalActiveStake` — CLAMPED, because it is a `NonZero Coin` upstream:
    //
    //   data PoolDistr = PoolDistr
    //     { unPoolDistr        :: !(Map (KeyHash StakePool) IndividualPoolStake)
    //     , pdTotalActiveStake :: !(NonZero Coin) }
    //
    // A literal 0 does not merely look odd, it fails to DECODE — `NonZero`'s reader
    // rejects it — so on a chain with no active stake (origin, or any pre-delegation
    // epoch) the whole reply is undecodable. This encoder clamped the ratio DENOMINATOR
    // on the line above and then wrote the unclamped value here. A real cardano-node
    // emits 1 here.
    encode_coin(enc, total_active_stake.max(1) as i128);
}

// ─── Stake encoding ───────────────────────────────────────────────────────────

fn encode_stake_address_info(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    addrs: &[crate::node::n2c_query::types::StakeAddressSnapshot],
) {
    // Wire format: array(2) [delegations_map, rewards_map]
    // delegations_map: Map<Credential, pool_hash(28)>
    // rewards_map: Map<Credential, Coin>
    // Credential: [0|1, hash(28)] — the account's own type, not always KeyHashObj
    // Both are `Map (Credential Staking) _`: `encodeMap`, keys in `Credential`'s
    // ledger order (script credentials first). The rows come from a hash map,
    // so `write_ledger_map` orders them.
    let delegated: Vec<_> = addrs
        .iter()
        .filter(|a| a.delegated_pool.is_some())
        .collect();
    let cmp_addr = |a: &&crate::node::n2c_query::types::StakeAddressSnapshot,
                    b: &&crate::node::n2c_query::types::StakeAddressSnapshot| {
        cmp_ledger_credential_parts(
            a.credential_type,
            &a.credential_hash,
            b.credential_type,
            &b.credential_hash,
        )
    };
    enc.array(2).ok();
    // Delegations map: `Map (Credential Staking) (KeyHash StakePool)`, `encodeMap`.
    write_ledger_map(enc, &delegated, cmp_addr, |enc, addr| {
        // Credential key
        enc.array(2).ok();
        enc.u8(addr.credential_type).ok();
        enc.bytes(&addr.credential_hash).ok();
        // Pool hash value
        if let Some(pool) = addr.delegated_pool.as_ref() {
            enc.bytes(pool).ok();
        } else {
            enc.bytes(&[]).ok();
        }
    });
    // Rewards map: `Map (Credential Staking) Coin`, `encodeMap`.
    let all: Vec<_> = addrs.iter().collect();
    write_ledger_map(enc, &all, cmp_addr, |enc, addr| {
        // Credential key
        enc.array(2).ok();
        enc.u8(addr.credential_type).ok();
        enc.bytes(&addr.credential_hash).ok();
        // Reward balance value
        enc.u64(addr.reward_balance).ok();
    });
}

fn encode_stake_snapshots(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    snapshots: &crate::node::n2c_query::types::StakeSnapshotsResult,
) {
    // Wire format: array(4) [pool_map, mark_total, set_total, go_total]
    // pool_map: Map<pool_hash(28), array(3) [mark_stake, set_stake, go_stake]>
    enc.array(4).ok();
    // `ssStakeSnapshots :: Map (KeyHash StakePool) StakeSnapshot`, `encodeMap`.
    write_ledger_map(
        enc,
        &snapshots.pools,
        |a, b| cmp_key_hash(&a.pool_id, &b.pool_id),
        |enc, pool| {
            enc.bytes(&pool.pool_id).ok();
            enc.array(3).ok();
            enc.u64(pool.mark_stake).ok();
            enc.u64(pool.set_stake).ok();
            enc.u64(pool.go_stake).ok();
        },
    );
    // Totals (NonZero Coin — must be >= 1)
    encode_coin(enc, snapshots.total_mark_stake.max(1) as i128);
    encode_coin(enc, snapshots.total_set_stake.max(1) as i128);
    encode_coin(enc, snapshots.total_go_stake.max(1) as i128);
}

/// `GetStakePools` reply: `Set (KeyHash StakePool)` through cardano-binary's
/// plain `ToCBOR`, NOT the ledger's `encodeSet`. ouroboros-consensus
/// `Shelley/Ledger/Query.hs` `encodeShelleyResult` has `GetStakePools -> toCBOR`
/// (every other Set-bearing reply uses `LC.toEraCBOR @era`), and cardano-binary
/// `ToCBOR (Set a) = encodeSetSkel` writes `encodeSetTag <> encodeListLen size`:
/// tag 258 and a DEFINITE length at every size, with no 23 threshold. So this
/// one site deliberately does not use [`open_tagged_set`].
fn encode_stake_pools(enc: &mut minicbor::Encoder<&mut Vec<u8>>, pool_ids: &[Vec<u8>]) {
    // CBOR canonical Set requires elements in sorted order
    let mut sorted_ids = pool_ids.to_owned();
    sorted_ids.sort();
    enc.tag(minicbor::data::Tag::new(258)).ok();
    enc.array(sorted_ids.len() as u64).ok();
    for pid in &sorted_ids {
        enc.bytes(pid).ok();
    }
}

fn encode_drep_stake_distr(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    entries: &[crate::node::n2c_query::types::DRepStakeEntry],
) {
    // Wire format: Map<DRep, Coin>
    // DRep: [0, keyhash(28)] | [1, scripthash(28)] | [2] | [3]
    // `Map DRep Coin`, `encodeMap`, keys in `Ord DRep` order.
    write_ledger_map(
        enc,
        entries,
        |a, b| {
            cmp_drep(
                a.drep_type,
                a.drep_hash.as_deref(),
                b.drep_type,
                b.drep_hash.as_deref(),
            )
        },
        |enc, entry| {
            match entry.drep_type {
                0 | 1 => {
                    enc.array(2).ok();
                    enc.u8(entry.drep_type).ok();
                    if let Some(ref h) = entry.drep_hash {
                        enc.bytes(h).ok();
                    }
                }
                _ => {
                    enc.array(1).ok();
                    enc.u8(entry.drep_type).ok();
                }
            }
            enc.u64(entry.stake).ok();
        },
    );
}

fn encode_filtered_vote_delegatees(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    delegatees: &[crate::node::n2c_query::types::VoteDelegateeEntry],
) {
    // Wire format: Map<Credential, DRep>
    // Credential: [0|1, hash(28)]
    // DRep: [0, keyhash(28)] | [1, scripthash(28)] | [2] | [3]
    // `Map (Credential Staking) DRep`, `encodeMap`, keys in `Ord Credential` order.
    write_ledger_map(
        enc,
        delegatees,
        |a, b| {
            cmp_ledger_credential_parts(
                a.credential_type,
                &a.credential_hash,
                b.credential_type,
                &b.credential_hash,
            )
        },
        |enc, entry| {
            // Key: Credential
            enc.array(2).ok();
            enc.u8(entry.credential_type).ok();
            enc.bytes(&entry.credential_hash).ok();
            // Value: DRep
            match entry.drep_type {
                0 | 1 => {
                    enc.array(2).ok();
                    enc.u8(entry.drep_type).ok();
                    if let Some(ref h) = entry.drep_hash {
                        enc.bytes(h).ok();
                    }
                }
                _ => {
                    enc.array(1).ok();
                    enc.u8(entry.drep_type).ok();
                }
            }
        },
    );
}

/// Encode `GetDRepDelegations` (tag 39, V23+) response.
///
/// Wire format per Haskell `ouroboros-consensus-cardano`
/// `Shelley/Ledger/Query.hs`:
///
/// ```text
/// Map<DRep, Set<Credential Staking>>
///   key   DRep        = array(2) [0|1, bstr(28)]
///                     | array(1) [2|3]                  (AlwaysAbstain / AlwaysNoConfidence)
///   value Set<Cred>   = tag(258) array(n) [Credential...]
///   Credential        = array(2) [0|1, bstr(28)]
/// ```
///
/// This is the OPPOSITE orientation of `GetFilteredVoteDelegatees` (tag 28),
/// which is keyed by stake credential.
fn encode_drep_delegations(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    groups: &[DRepDelegationGroup],
) {
    // `Map DRep (Set (Credential Staking))`, `encodeMap`, keys in `Ord DRep` order.
    write_ledger_map(
        enc,
        groups,
        |a, b| {
            cmp_drep(
                a.drep.drep_type,
                a.drep.drep_hash.as_deref(),
                b.drep.drep_type,
                b.drep.drep_hash.as_deref(),
            )
        },
        |enc, group| {
            // Key: DRep
            encode_drep_key(enc, &group.drep);
            // Value: Set (Credential Staking), in `Credential`'s ledger order
            // (script credentials first), not the numeric (type, hash) order.
            encode_credential_set(enc, &group.credentials);
        },
    );
}

/// Encode a wire-format DRep value (used as the map key for tag 39).
fn encode_drep_key(enc: &mut minicbor::Encoder<&mut Vec<u8>>, drep: &DRepKey) {
    match drep.drep_type {
        0 | 1 => {
            enc.array(2).ok();
            enc.u8(drep.drep_type).ok();
            if let Some(ref h) = drep.drep_hash {
                enc.bytes(h).ok();
            } else {
                // Defensive: a KeyHash/ScriptHash DRep with no hash is malformed.
                enc.bytes(&[]).ok();
            }
        }
        _ => {
            enc.array(1).ok();
            enc.u8(drep.drep_type).ok();
        }
    }
}

// ─── Governance encoding ──────────────────────────────────────────────────────

fn encode_gov_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    gov: &crate::node::n2c_query::types::GovStateSnapshot,
) {
    // ConwayGovState = array(7):
    //   [0] Proposals, [1] Committee, [2] Constitution,
    //   [3] curPParams, [4] prevPParams, [5] FuturePParams,
    //   [6] DRepPulsingState
    enc.array(7).ok();

    // [0] Proposals = array(2) [roots, values]
    enc.array(2).ok();
    // roots = array(4) of StrictMaybe GovPurposeId
    // Order: [PParamUpdate, HardFork, Committee, Constitution]
    enc.array(4).ok();
    let roots = [
        &gov.enacted_pparam_update,
        &gov.enacted_hard_fork,
        &gov.enacted_committee,
        &gov.enacted_constitution,
    ];
    for root in &roots {
        match root {
            Some((tx_hash, action_index)) => {
                // StrictMaybe Just = array(1) [GovActionId]
                enc.array(1).ok();
                enc.array(2).ok();
                enc.bytes(tx_hash).ok();
                enc.u32(*action_index).ok();
            }
            None => {
                enc.array(0).ok(); // StrictMaybe Nothing = array(0)
            }
        }
    }
    // values = `OMap GovActionId GovActionState`, written as
    // `encodeStrictSeq encCBOR (toStrictSeq omap)` (cardano-data
    // `Data/OMap/Strict.hs` L423-424): no tag, definite up to 23 elements and
    // indefinite above.
    let proposals_indef = open_variable_array(enc, gov.proposals.len());
    for p in &gov.proposals {
        encode_gov_action_state(enc, p);
    }
    close_if_indefinite(enc, proposals_indef);

    // [1] Committee = StrictMaybe(array(2) [Map<ColdCred,EpochNo>, UnitInterval])
    if gov.committee.members.is_empty() && gov.committee.threshold.is_none() {
        enc.array(0).ok(); // StrictMaybe Nothing
    } else {
        enc.array(1).ok(); // StrictMaybe Just
        enc.array(2).ok();
        // `Map (Credential ColdCommitteeRole) EpochNo`, `encodeMap`.
        write_ledger_map(
            enc,
            &gov.committee.members,
            |a, b| {
                cmp_ledger_credential_parts(
                    a.cold_credential_type,
                    &a.cold_credential,
                    b.cold_credential_type,
                    &b.cold_credential,
                )
            },
            |enc, m| {
                // Key: Credential [type, hash]
                enc.array(2).ok();
                enc.u8(m.cold_credential_type).ok();
                enc.bytes(&m.cold_credential).ok();
                // Value: expiry epoch
                enc.u64(m.expiry_epoch.unwrap_or(0)).ok();
            },
        );
        // UnitInterval (quorum threshold)
        if let Some((num, den)) = gov.committee.threshold {
            encode_tagged_rational(enc, num, den);
        } else {
            encode_tagged_rational(enc, 2, 3); // default 2/3
        }
    }

    // [2] Constitution = array(2) [Anchor, StrictMaybe ScriptHash]
    enc.array(2).ok();
    // Anchor = array(2) [url, hash]
    enc.array(2).ok();
    enc.str(&gov.constitution_url).ok();
    enc.bytes(&gov.constitution_hash).ok();
    // StrictMaybe ScriptHash (null-encoded: null=Nothing, bytes=Just)
    if let Some(ref script) = gov.constitution_script {
        enc.bytes(script).ok();
    } else {
        enc.null().ok();
    }

    // [3] curPParams = array(31), or 54 in Dijkstra
    encode_protocol_params_cbor(enc, &gov.cur_pparams);

    // [4] prevPParams = array(31), or 54 in Dijkstra
    encode_protocol_params_cbor(enc, &gov.prev_pparams);

    // [5] FuturePParams (#977) — a real tagged sum, not a constant.
    //
    // Verified against real preview epoch-1259 bytes by
    // `dugite-serialization`'s `decode_future_pparams`:
    //
    //   NoPParamsUpdate          -> array(1) [0]
    //   DefinitePParamsUpdate pp -> array(2) [1, pp]
    //   PotentialPParamsUpdate m -> array(2) [2, <array(0) | array(1) [pp]>]
    //
    // The inner value of tag 2 is a `StrictMaybe`: `array(0)` for SNothing,
    // `array(1) [pp]` for SJust. This was hardcoded to tag 0 until #977, which
    // is right for the LATER part of every epoch and wrong for the earlier
    // part — on mainnet, the first ~40%.
    match (gov.future_pparams_tag, gov.future_pparams.as_ref()) {
        // Definite ALWAYS carries the params, directly — no StrictMaybe
        // wrapper, unlike Potential below.
        (1, Some(pp)) => {
            enc.array(2).ok();
            enc.u32(1).ok();
            encode_protocol_params_cbor(enc, pp);
        }
        // A Definite update with no payload is not representable upstream, so
        // the tag must NOT be written at all: degrade wholly to
        // NoPParamsUpdate rather than emit a frame cardano-cli cannot decode.
        (1, None) => {
            enc.array(1).ok();
            enc.u32(0).ok();
        }
        (2, payload) => {
            enc.array(2).ok();
            enc.u32(2).ok();
            match payload {
                Some(pp) => {
                    enc.array(1).ok(); // SJust
                    encode_protocol_params_cbor(enc, pp);
                }
                None => {
                    enc.array(0).ok(); // SNothing
                }
            }
        }
        _ => {
            enc.array(1).ok();
            enc.u32(0).ok();
        }
    }

    // [6] DRepPulsingState — always the `DRComplete` form (#992).
    //
    // ```haskell
    // instance EncCBOR (DRepPulsingState era) where
    //   encCBOR (DRComplete x y) = encode (Rec DRComplete !> To x !> To y)
    //   encCBOR x@(DRPulsing (DRepPulser {})) = encode (Rec DRComplete !> To snap !> To ratstate)
    //     where (snap, ratstate) = finishDRepPulser x
    // ```
    //
    // A `Rec` with no constructor tag: array(2) [PulsingSnapshot, RatifyState].
    //
    // This was hardcoded EMPTY — four empty collections and `rsDelayed =
    // false` — beside an `EnactState` that was a second hand-written copy of
    // the one in `encode_ratify_state`. Both halves of that are now gone: the
    // real pulser is encoded, and the `RatifyState` (EnactState included) is
    // produced by the SAME function tag 32 uses, so tag 24 and tag 32 cannot
    // drift apart.
    enc.array(2).ok();

    // PulsingSnapshot = array(4):
    //   [0] psProposals:  StrictSeq GovActionState (CBOR array, not map)
    //   [1] psDRepDistr:  Map DRep (CompactForm Coin)
    //   [2] psDRepState:  Map (Credential DRepRole) DRepState
    //   [3] psPoolDistr:  Map (KeyHash StakePool) (CompactForm Coin)
    enc.array(4).ok();
    // `psProposals :: StrictSeq GovActionState` goes through `encodeStrictSeq`
    // like every other Seq: indefinite above 23 elements.
    let ps_proposals_indef = open_variable_array(enc, gov.pulser_proposals.len());
    for p in &gov.pulser_proposals {
        encode_gov_action_state(enc, p);
    }
    close_if_indefinite(enc, ps_proposals_indef);
    encode_drep_stake_distr(enc, &gov.pulser_drep_distr);
    encode_drep_state(enc, &gov.pulser_drep_state);
    // `psPoolDistr` is `finalVotingStakePoolDistr ^. vspdIndividualStakeL`
    // (`finishDRepPulser`, `Conway/Governance/DRepPulser.hs` L398): the new mark
    // plus the proposal deposits. The freeze keeps only pools with a delegator,
    // as `calculatePoolDistr'` does, zero-stake ones included.
    let pool_distr: Vec<_> = gov.pulser_pool_distr.iter().collect();
    // `Map (KeyHash StakePool) (CompactForm Coin)`, `encodeMap`.
    write_ledger_map(
        enc,
        &pool_distr,
        |a, b| cmp_key_hash(&a.0, &b.0),
        |enc, (pool_id, stake)| {
            enc.bytes(pool_id).ok();
            enc.u64(*stake).ok();
        },
    );

    // RatifyState — shared with tag 32.
    encode_ratify_state(
        enc,
        gov,
        &gov.ratify_enacted,
        &gov.ratify_expired,
        gov.ratify_delayed,
    );
}

/// `Ord (Credential kr)` as cardano-ledger derives it, over the wire pair
/// `(tag, hash28)` (`0` = KeyHashObj, `1` = ScriptHashObj).
///
/// ```haskell
/// data Credential (kr :: KeyRole)
///   = ScriptHashObj !ScriptHash
///   | KeyHashObj !(KeyHash kr)
///   deriving (Show, Eq, Generic, Ord)
/// ```
///
/// `ScriptHashObj` is declared FIRST, so every script credential sorts before
/// every key credential, and the hash only breaks ties within a constructor.
/// That is the opposite of the numeric wire tag, so a plain tuple sort
/// (`(0, _) < (1, _)`) puts the two groups in the wrong order. `encodeSet`
/// writes a `Set (Credential _)` in this order (`foldMap'` over the set).
pub(crate) fn cmp_ledger_credential<H: AsRef<[u8]>>(
    a: &(u8, H),
    b: &(u8, H),
) -> std::cmp::Ordering {
    cmp_ledger_credential_parts(a.0, a.1.as_ref(), b.0, b.1.as_ref())
}

/// [`cmp_ledger_credential`] over borrowed `(tag, hash)` parts.
pub(crate) fn cmp_ledger_credential_parts(
    a_tag: u8,
    a_hash: &[u8],
    b_tag: u8,
    b_hash: &[u8],
) -> std::cmp::Ordering {
    // ScriptHashObj (tag 1) ranks 0; KeyHashObj (tag 0) ranks 1.
    let rank = |tag: u8| u8::from(tag != 1);
    rank(a_tag)
        .cmp(&rank(b_tag))
        .then_with(|| a_hash.cmp(b_hash))
}

/// `Either`'s derived `Ord` over `Coin` and `Credential` (script credentials sort first).
///
/// Lives here, not in `protocol`, because the reply encoder sorts with it and
/// the fuzz crate compiles this file without `protocol` (`fuzz/src/node/n2c_query`).
pub(crate) fn cmp_non_myopic_key(
    a: &crate::node::n2c_query::types::NonMyopicKey,
    b: &crate::node::n2c_query::types::NonMyopicKey,
) -> std::cmp::Ordering {
    use crate::node::n2c_query::types::NonMyopicKey;
    use std::cmp::Ordering;
    match (a, b) {
        (NonMyopicKey::Coin(x), NonMyopicKey::Coin(y)) => x.cmp(y),
        (NonMyopicKey::Coin(_), NonMyopicKey::Credential(..)) => Ordering::Less,
        (NonMyopicKey::Credential(..), NonMyopicKey::Coin(_)) => Ordering::Greater,
        (NonMyopicKey::Credential(ka, ha), NonMyopicKey::Credential(kb, hb)) => {
            cmp_ledger_credential_parts(*ka, ha, *kb, hb)
        }
    }
}

/// Encode a `Set (Credential _)` as `encodeSet` does: `tag(258)`, a definite
/// array up to 23 elements and an indefinite one above, elements in
/// [`cmp_ledger_credential`] order, each `[tag, hash28]`.
fn encode_credential_set(enc: &mut minicbor::Encoder<&mut Vec<u8>>, creds: &[(u8, [u8; 28])]) {
    let mut sorted: Vec<&(u8, [u8; 28])> = creds.iter().collect();
    sorted.sort_by(|a, b| cmp_ledger_credential(a, b));
    let indef = open_tagged_set(enc, sorted.len());
    for (cred_type, cred_hash) in sorted {
        enc.array(2).ok();
        enc.u8(*cred_type).ok();
        enc.bytes(cred_hash).ok();
    }
    close_if_indefinite(enc, indef);
}

fn encode_drep_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    dreps: &[crate::node::n2c_query::types::DRepSnapshot],
) {
    // Wire format: Map<Credential, DRepState>
    //   Credential: [0|1, hash(28)]
    //   DRepState: array(4) [expiry, maybe_anchor, deposit, tag(258)[delegators]]
    // `Map (Credential DRepRole) DRepState`: keys ascend in `Credential`'s
    // ledger order. The snapshot is built from a hash map, so sort here.
    let mut dreps: Vec<&crate::node::n2c_query::types::DRepSnapshot> = dreps.iter().collect();
    dreps.sort_by(|a, b| {
        cmp_ledger_credential_parts(
            a.credential_type,
            &a.credential_hash,
            b.credential_type,
            &b.credential_hash,
        )
    });
    // `Map (Credential DRepRole) DRepState`: `encodeMap`, indefinite above 23.
    let dreps_indef = open_variable_map(enc, dreps.len());
    for drep in dreps {
        // Key: Credential
        enc.array(2).ok();
        enc.u8(drep.credential_type).ok();
        enc.bytes(&drep.credential_hash).ok();
        // Value: DRepState array(4)
        enc.array(4).ok();
        // [0] drepExpiry (EpochNo)
        enc.u64(drep.expiry_epoch).ok();
        // [1] drepAnchor (StrictMaybe Anchor)
        if let (Some(url), Some(hash)) = (&drep.anchor_url, &drep.anchor_hash) {
            enc.array(1).ok(); // SJust
            enc.array(2).ok(); // Anchor
            enc.str(url).ok();
            enc.bytes(hash).ok();
        } else {
            enc.array(0).ok(); // SNothing
        }
        // [2] drepDeposit (Coin)
        enc.u64(drep.deposit).ok();
        // [3] drepDelegs :: Set (Credential Staking). Each delegator keeps
        // its own type: a script stake credential is `[1, hash]` and sorts
        // before every key credential. Every delegator used to be written
        // as `[0, hash]` in raw-hash order.
        encode_credential_set(enc, &drep.delegators);
    }
    close_if_indefinite(enc, dreps_indef);
}

/// `GetCommitteeMembersState` (tag 27).
///
/// The member set is the UNION of the live committee and the post-ratification
/// one, per `queryCommitteeMembersState`:
///
/// ```haskell
/// relevantColdKeys = withFilteredColdCreds $ Set.unions
///   [ Map.keysSet comMembers, Map.keysSet comStateMembers, Map.keysSet nextComMembers ]
/// ```
///
/// A member present only in `nextComMembers` reports `MemberStatus` =
/// `Unrecognized` (status is "not in comMembers"), `cmsExpiration` = `SNothing`
/// (`Map.lookup ck comMembers`), and `NextEpochChange` = `ToBeEnacted`. Without
/// the union that outcome is unreachable, so this cannot be narrowed back to
/// the live members alone.
fn encode_committee_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    committee: &crate::node::n2c_query::types::CommitteeSnapshot,
    next: &crate::node::n2c_query::types::NextCommittee,
    filter: &crate::node::n2c_query::types::CommitteeFilter,
) {
    let next_members = next.as_ref().map(|n| &n.members);
    let current_epoch = committee.current_epoch;

    // Members present in the next committee but not the live one — the
    // `ToBeEnacted` set. Emitted after the live members; the wire type is a
    // `Map`, whose CBOR key order is ascending, so the whole set is sorted
    // together below rather than appended blind.
    let live_keys: std::collections::BTreeSet<(u8, Vec<u8>)> = committee
        .members
        .iter()
        .chain(committee.state_only.iter())
        .map(|m| (m.cold_credential_type, m.cold_credential.clone()))
        .collect();
    let incoming: Vec<(u8, Vec<u8>)> = next_members
        .map(|nm| {
            nm.keys()
                .filter(|k| !live_keys.contains(*k))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    // Wire format: array(3) [map_members, maybe_threshold, epoch]
    enc.array(3).ok();
    // [0] Map<ColdCredential, CommitteeMemberState>
    // `Map (Credential ColdCommitteeRole) CommitteeMemberState`: `encodeMap`,
    // indefinite above 23 members.
    // One `Map`, so one order: live and incoming members interleave by
    // `Credential`'s ledger order (script credentials first), not live-then-new.
    //
    // Three sources, `Set.unions [keysSet comMembers, keysSet comStateMembers, keysSet
    // nextComMembers]`: the live committee, committee-state entries of credentials outside it
    // (`state_only`), and credentials only the post-ratification committee names (`incoming`).
    // The `bool` is `Map.member cold comMembers`.
    /// `(cold type, cold hash, Some((member, Map.member cold comMembers)))`, `None` for a
    /// credential only the post-ratification committee names.
    type Row<'a> = (
        u8,
        &'a [u8],
        Option<(
            &'a crate::node::n2c_query::types::CommitteeMemberSnapshot,
            bool,
        )>,
    );
    let mut rows: Vec<Row<'_>> = committee
        .members
        .iter()
        .map(|m| (true, m))
        .chain(committee.state_only.iter().map(|m| (false, m)))
        .map(|(in_committee, m)| {
            (
                m.cold_credential_type,
                m.cold_credential.as_slice(),
                Some((m, in_committee)),
            )
        })
        .chain(incoming.iter().map(|k| (k.0, k.1.as_slice(), None)))
        .collect();
    rows.sort_by(|a, b| cmp_ledger_credential_parts(a.0, a.1, b.0, b.1));
    // `queryCommitteeMembersState`'s three filters (an empty set selects all).
    rows.retain(|(row_type, row_hash, row_member)| match row_member {
        Some((m, in_committee)) => filter.admits(
            (*row_type, row_hash),
            // Only an authorised member has a hot credential
            // (`CommitteeHotCredential`); resigned / not-authorised do not.
            (m.hot_status == 0)
                .then(|| {
                    m.hot_credential
                        .as_deref()
                        .map(|h| (m.hot_credential_type, h))
                })
                .flatten(),
            m.member_status,
            *in_committee,
        ),
        // In the post-ratification committee only: status `Unrecognized`, no hot key.
        None => filter.admits((*row_type, row_hash), None, 2, false),
    });
    let members_indef = open_variable_map(enc, rows.len());
    for (inc_type, inc_hash, row_member) in rows {
        if let Some((member, _)) = row_member {
            // Key: Credential [type, hash(28)]
            enc.array(2).ok();
            enc.u8(member.cold_credential_type).ok();
            enc.bytes(&member.cold_credential).ok();
            // Value: CommitteeMemberState array(4)
            enc.array(4).ok();
            // [0] HotCredAuthStatus (Sum type)
            match member.hot_status {
                0 => {
                    // MemberAuthorized: [0, credential]
                    enc.array(2).ok();
                    enc.u32(0).ok();
                    if let Some(hot) = &member.hot_credential {
                        enc.array(2).ok();
                        enc.u8(member.hot_credential_type).ok(); // 0=KeyHashObj, 1=ScriptHashObj
                        enc.bytes(hot).ok();
                    }
                }
                1 => {
                    // MemberNotAuthorized: [1]
                    enc.array(1).ok();
                    enc.u32(1).ok();
                }
                _ => {
                    // MemberResigned: [2, Maybe Anchor]
                    enc.array(2).ok();
                    enc.u32(2).ok();
                    encode_resignation_anchor(enc, member);
                }
            }
            // [1] MemberStatus enum (0=Active, 1=Expired, 2=Unrecognized)
            enc.u8(member.member_status).ok();
            // [2] Maybe EpochNo (expiration)
            if let Some(exp) = member.expiry_epoch {
                enc.array(1).ok();
                enc.u64(exp).ok();
            } else {
                enc.array(0).ok();
            }
            // [3] NextEpochChange — a pure comparison of the live committee
            // against the post-ratification one:
            //
            //   nextEpochChange ck
            //     | not inCurrent && inNext = ToBeEnacted
            //     | not inNext              = ToBeRemoved
            //     | Just curTerm <- lookupCurrent, Just nextTerm <- lookupNext
            //     , curTerm /= nextTerm, not expiringNext = TermAdjusted nextTerm
            //     | expiringCurrent || expiringNext = ToBeExpired
            //     | otherwise = NoChangeExpected
            //     where expiringCurrent = lookupCurrent == Just currentEpoch
            //           expiringNext    = lookupNext    == Just currentEpoch
            //
            // (cardano-ledger `Api/State/Query.hs`.) Encoded as a Sum:
            // 0 ToBeEnacted, 1 ToBeRemoved, 2 NoChangeExpected, 3 ToBeExpired,
            // 4 TermAdjusted EpochNo. This was unconditionally `NoChangeExpected`.
            {
                let key = (member.cold_credential_type, member.cold_credential.clone());
                let lookup_current = member.expiry_epoch;
                let lookup_next = next_members.and_then(|nm| nm.get(&key).copied());
                let expiring_current = lookup_current == Some(current_epoch);
                let expiring_next = lookup_next == Some(current_epoch);
                match (lookup_current, lookup_next) {
                    // `not inCurrent && inNext`: a committee-state entry for a credential the
                    // ratification pass is about to seat.
                    (None, Some(_)) => {
                        enc.array(1).ok();
                        enc.u32(0).ok(); // ToBeEnacted
                    }
                    // `not inNext` — includes the SNothing case (NoConfidence),
                    // where every sitting member is on its way out.
                    (_, None) => {
                        enc.array(1).ok();
                        enc.u32(1).ok(); // ToBeRemoved
                    }
                    (Some(cur), Some(nxt)) if cur != nxt && !expiring_next => {
                        enc.array(2).ok();
                        enc.u32(4).ok(); // TermAdjusted
                        enc.u64(nxt).ok();
                    }
                    _ if expiring_current || expiring_next => {
                        enc.array(1).ok();
                        enc.u32(3).ok(); // ToBeExpired
                    }
                    _ => {
                        enc.array(1).ok();
                        enc.u32(2).ok(); // NoChangeExpected
                    }
                }
            }
        } else {
            // Incoming members: in the next committee only. `ToBeEnacted`, status
            // Unrecognized, no expiration (upstream reads `cmsExpiration` from the
            // CURRENT committee, which does not contain them).
            enc.array(2).ok();
            enc.u8(inc_type).ok();
            enc.bytes(inc_hash).ok();
            enc.array(4).ok();
            enc.array(1).ok();
            enc.u32(1).ok(); // HotCredAuthStatus: MemberNotAuthorized
            enc.u8(2).ok(); // MemberStatus: Unrecognized
            enc.array(0).ok(); // cmsExpiration: SNothing
            enc.array(1).ok();
            enc.u32(0).ok(); // NextEpochChange: ToBeEnacted
        }
    }
    close_if_indefinite(enc, members_indef);
    // [1] Maybe UnitInterval (threshold)
    if let Some((num, den)) = committee.threshold {
        enc.array(1).ok();
        encode_tagged_rational(enc, num, den);
    } else {
        enc.array(0).ok();
    }
    // [2] Current epoch
    enc.u64(committee.current_epoch).ok();
}

fn encode_constitution(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    url: &str,
    data_hash: &[u8],
    script_hash: Option<&[u8]>,
) {
    // Constitution = array(2) [Anchor, StrictMaybe ScriptHash]
    enc.array(2).ok();
    // Anchor = array(2) [url, hash]
    enc.array(2).ok();
    enc.str(url).ok();
    enc.bytes(data_hash).ok();
    // StrictMaybe ScriptHash (null-encoded)
    if let Some(script) = script_hash {
        enc.bytes(script).ok();
    } else {
        enc.null().ok();
    }
}

/// Encode a single `GovActionState` as CBOR `array(7)`.
pub(crate) fn encode_gov_action_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    p: &ProposalSnapshot,
) {
    // GovActionState = array(7)
    //   [0] gasId, [1] committeeVotes, [2] drepVotes,
    //   [3] spoVotes, [4] procedure, [5] proposedIn, [6] expiresAfter
    enc.array(7).ok();
    // [0] GovActionId = array(2) [tx_hash, action_index]
    enc.array(2).ok();
    enc.bytes(&p.tx_id).ok();
    enc.u32(p.action_index).ok();
    // [1] committeeVotes = Map<Credential, Vote>
    // Credential = [cred_type, hash(28)], Vote = uint (0=No, 1=Yes, 2=Abstain)
    // All three vote maps are plain `Map`s (`Governance/Procedures.hs` L234-236),
    // written with `encodeMap`: ascending key order, indefinite above 23 entries.
    let write_credential_votes = |enc: &mut minicbor::Encoder<&mut Vec<u8>>,
                                  votes: &[(Vec<u8>, u8, u8)]| {
        write_ledger_map(
            enc,
            votes,
            |a, b| cmp_ledger_credential_parts(a.1, &a.0, b.1, &b.0),
            |enc, (hash, cred_type, vote)| {
                enc.array(2).ok();
                enc.u8(*cred_type).ok();
                enc.bytes(hash).ok();
                enc.u8(*vote).ok();
            },
        );
    };
    write_credential_votes(enc, &p.committee_votes);
    // [2] drepVotes = Map<Credential, Vote>
    write_credential_votes(enc, &p.drep_votes);
    // [3] spoVotes = Map<KeyHash, Vote>
    // SPO uses bare KeyHash (28 bytes), not wrapped Credential
    write_ledger_map(
        enc,
        &p.spo_votes,
        |a, b| cmp_key_hash(&a.0, &b.0),
        |enc, (pool_hash, vote)| {
            enc.bytes(pool_hash).ok();
            enc.u8(*vote).ok();
        },
    );
    // [4] ProposalProcedure = array(4) [deposit, return_addr, gov_action, anchor]
    enc.array(4).ok();
    enc.u64(p.deposit).ok();
    enc.bytes(&p.return_addr).ok();
    // gov_action = sum type tagged by action type
    encode_gov_action(enc, &p.gov_action);
    // anchor = array(2) [url, hash]
    enc.array(2).ok();
    enc.str(&p.anchor_url).ok();
    enc.bytes(&p.anchor_hash).ok();
    // [5] proposedIn (EpochNo)
    enc.u64(p.proposed_epoch).ok();
    // [6] expiresAfter (EpochNo)
    enc.u64(p.expires_epoch).ok();
}

/// Encode a `GovAction` as a CBOR sum type tag.
///
/// We encode a simplified version since we only have the action type string.
/// Encode a `GovAction` exactly as `EncCBOR (GovAction era)` does
/// (`Conway/Governance/Procedures.hs:815-947`).
///
/// `Sum Ctor n !> f1 !> .. !> fN` is
/// `encodeListLen (N+1) <> encodeWord8 n <> f1 <> .. <> fN`, so every variant is
/// an array whose length is its field count plus one for the tag:
///
///   [0, gid|null, ppu, policy|null]              ParameterChange
///   [1, gid|null, [major, minor]]                HardForkInitiation
///   [2, {acct => coin}, policy|null]             TreasuryWithdrawals
///   [3, gid|null]                                NoConfidence
///   [4, gid|null, removeSet, {cred => epoch}, q] UpdateCommittee
///   [5, gid|null, [anchor, script|null]]         NewConstitution
///   [6]                                          InfoAction
///
/// `gid` is `encodeNullStrictMaybe`: null when there is no previous action.
///
/// This previously took only the action-type *string* and emitted hardcoded
/// placeholders — nulls, empty maps, a zero ProtVer, an empty anchor and a
/// literal 2/3 threshold — so every payload came back structurally valid but
/// substantively empty (#906). `ProposalSnapshot` has carried the real
/// `GovAction` all along.
fn encode_gov_action(enc: &mut minicbor::Encoder<&mut Vec<u8>>, action: &GovAction) {
    match action {
        GovAction::ParameterChange {
            prev_action_id,
            protocol_param_update,
            policy_hash,
        } => {
            enc.array(4).ok();
            enc.u32(0).ok();
            encode_opt_gov_action_id(enc, prev_action_id.as_ref());
            // Reuse the canonical tx-side encoder so the ParameterChange body is
            // byte-identical to the one the ledger accepted on chain.
            let ppu =
                dugite_serialization::encode::encode_protocol_param_update(protocol_param_update);
            enc.writer_mut().extend_from_slice(&ppu);
            encode_opt_script_hash(enc, policy_hash.as_ref());
        }
        GovAction::HardForkInitiation {
            prev_action_id,
            protocol_version,
        } => {
            enc.array(3).ok();
            enc.u32(1).ok();
            encode_opt_gov_action_id(enc, prev_action_id.as_ref());
            // ProtVer is a CBORGroup: one slot holding array(2)[major, minor].
            enc.array(2).ok();
            enc.u64(protocol_version.0).ok();
            enc.u64(protocol_version.1).ok();
        }
        GovAction::TreasuryWithdrawals {
            withdrawals,
            policy_hash,
        } => {
            enc.array(3).ok();
            enc.u32(2).ok();
            // Map AccountAddress -> Coin. The key is the raw 29-byte reward
            // account (header byte + 28-byte credential) as one bytestring.
            //
            // `Map AccountAddress Coin`, `encodeMap`, keys in `Ord AccountAddress`
            // order (network, then credential with script before key).
            let withdrawals: Vec<_> = withdrawals.iter().collect();
            write_ledger_map(
                enc,
                &withdrawals,
                |a, b| dugite_primitives::redeemer_order::cmp_reward_account_ledger(a.0, b.0),
                |enc, (acct, coin)| {
                    enc.bytes(acct).ok();
                    enc.u64(coin.0).ok();
                },
            );
            encode_opt_script_hash(enc, policy_hash.as_ref());
        }
        GovAction::NoConfidence { prev_action_id } => {
            enc.array(2).ok();
            enc.u32(3).ok();
            encode_opt_gov_action_id(enc, prev_action_id.as_ref());
        }
        GovAction::UpdateCommittee {
            prev_action_id,
            members_to_remove,
            members_to_add,
            threshold,
        } => {
            enc.array(5).ok();
            enc.u32(4).ok();
            encode_opt_gov_action_id(enc, prev_action_id.as_ref());
            // Set (Credential ColdCommitteeRole) — tag 258 wrapped array.
            // Elements in `Ord Credential` order (script before key).
            let mut to_remove: Vec<_> = members_to_remove.iter().collect();
            to_remove.sort_by(|a, b| cmp_credential(a, b));
            let remove_indef = open_tagged_set(enc, to_remove.len());
            for cred in to_remove {
                encode_credential(enc, cred);
            }
            close_if_indefinite(enc, remove_indef);
            // `Map (Credential ColdCommitteeRole) EpochNo`, `encodeMap`.
            let to_add: Vec<_> = members_to_add.iter().collect();
            write_ledger_map(
                enc,
                &to_add,
                |a, b| cmp_credential(a.0, b.0),
                |enc, (cred, epoch)| {
                    encode_credential(enc, cred);
                    enc.u64(**epoch).ok();
                },
            );
            encode_tagged_rational(enc, threshold.numerator, threshold.denominator);
        }
        GovAction::NewConstitution {
            prev_action_id,
            constitution,
        } => {
            enc.array(3).ok();
            enc.u32(5).ok();
            encode_opt_gov_action_id(enc, prev_action_id.as_ref());
            // Constitution = array(2)[anchor, guardrails script hash | null]
            enc.array(2).ok();
            enc.array(2).ok();
            enc.str(&constitution.anchor.url).ok();
            enc.bytes(constitution.anchor.data_hash.as_ref()).ok();
            encode_opt_script_hash(enc, constitution.script_hash.as_ref());
        }
        GovAction::InfoAction => {
            enc.array(1).ok();
            enc.u32(6).ok();
        }
    }
}

/// `encodeNullStrictMaybe encCBOR` over a `GovActionId`: null, or array(2).
fn encode_opt_gov_action_id(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    id: Option<&dugite_primitives::transaction::GovActionId>,
) {
    match id {
        None => {
            enc.null().ok();
        }
        Some(id) => {
            enc.array(2).ok();
            enc.bytes(id.transaction_id.as_ref()).ok();
            enc.u32(id.action_index).ok();
        }
    }
}

/// `encodeNullStrictMaybe encCBOR` over a script hash: null, or bytes(28).
fn encode_opt_script_hash(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    hash: Option<&dugite_primitives::hash::Hash28>,
) {
    match hash {
        None => {
            enc.null().ok();
        }
        Some(h) => {
            enc.bytes(h.as_ref()).ok();
        }
    }
}

/// Credential = array(2)[0=key|1=script, hash(28)].
/// `Ord (Credential kr)` over the primitives type: script hashes first.
fn cmp_credential(
    a: &dugite_primitives::credentials::Credential,
    b: &dugite_primitives::credentials::Credential,
) -> std::cmp::Ordering {
    use dugite_primitives::credentials::Credential;
    let parts = |c: &Credential| match c {
        Credential::VerificationKey(h) => (0u8, h.as_ref().to_vec()),
        Credential::Script(h) => (1u8, h.as_ref().to_vec()),
    };
    cmp_ledger_credential(&parts(a), &parts(b))
}

fn encode_credential(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    cred: &dugite_primitives::credentials::Credential,
) {
    use dugite_primitives::credentials::Credential;
    enc.array(2).ok();
    match cred {
        Credential::VerificationKey(h) => {
            enc.u8(0).ok();
            enc.bytes(h.as_ref()).ok();
        }
        Credential::Script(h) => {
            enc.u8(1).ok();
            enc.bytes(h.as_ref()).ok();
        }
    }
}

/// The committee AFTER this epoch's ratification pass applies — Haskell's
/// `getNextEpochCommitteeMembers`:
///
/// ```haskell
/// getNextEpochCommitteeMembers nes =
///   let ratifyState = queryRatifyState nes
///       committee = ratifyState ^. rsEnactStateL . ensCommitteeL
///    in foldMap' committeeMembers committee
/// ```
///
/// `EnactState` is RATIFY's fold accumulator: `mkEnactState` seeds
/// `ensCommittee` from the live committee at boundary time and the fold then
/// updates it in place for each ACCEPTED action. So the value a client sees is
/// the live committee with this pass's accepted committee-changing actions
/// already applied — not the still-live one.
///
/// Oracle-verified against `Conway/Rules/Enact.hs`:
///
/// ```haskell
/// NoConfidence _ -> st & ensCommitteeL .~ SNothing
///
/// UpdateCommittee _ membersToRemove membersToAdd newThreshold ->
///   st & ensCommitteeL %~ SJust . updatedCommittee membersToRemove membersToAdd newThreshold
///
/// updatedCommittee membersToRemove membersToAdd newThreshold committee =
///   case committee of
///     SNothing -> Committee membersToAdd newThreshold
///     SJust (Committee currentMembers _) ->
///       let newCommitteeMembers =
///             Map.union membersToAdd (currentMembers `Map.withoutKeys` membersToRemove)
///        in Committee newCommitteeMembers newThreshold
/// ```
///
/// `Map.union` is LEFT-biased, so an added member overrides a surviving one of
/// the same credential (remove-then-insert reproduces that), and the threshold
/// is REPLACED rather than merged.
///
/// This one derivation feeds both halves of #1020: `EnactState.ensCommittee`
/// in `encode_ratify_state`, and `NextEpochChange` in `encode_committee_state`
/// — which is defined purely as a comparison against exactly this value.
pub(crate) fn committee_after_enacted(
    live: &crate::node::n2c_query::types::CommitteeSnapshot,
    enacted: &[(ProposalSnapshot, GovActionId)],
) -> crate::node::n2c_query::types::NextCommittee {
    use crate::node::n2c_query::types::NextCommitteeData;
    use dugite_primitives::credentials::Credential;

    fn cred_key(c: &Credential) -> (u8, Vec<u8>) {
        match c {
            Credential::VerificationKey(h) => (0, h.as_ref().to_vec()),
            Credential::Script(h) => (1, h.as_ref().to_vec()),
        }
    }

    // `SNothing` iff there is no committee at all — the same test
    // `encode_ratify_state` has always used for the live value.
    let mut present = !(live.members.is_empty() && live.threshold.is_none());
    let mut members: std::collections::BTreeMap<(u8, Vec<u8>), u64> = live
        .members
        .iter()
        .map(|m| {
            (
                (m.cold_credential_type, m.cold_credential.clone()),
                m.expiry_epoch.unwrap_or(0),
            )
        })
        .collect();
    let mut threshold = live.threshold.unwrap_or((2, 3));

    for (proposal, _gas_id) in enacted {
        match &proposal.gov_action {
            GovAction::NoConfidence { .. } => {
                present = false;
                members.clear();
            }
            GovAction::UpdateCommittee {
                members_to_remove,
                members_to_add,
                threshold: new_threshold,
                ..
            } => {
                // `SNothing -> Committee membersToAdd newThreshold`: a committee
                // cleared earlier in the SAME fold starts from empty, it does
                // not resurrect the live members.
                if !present {
                    members.clear();
                }
                for c in members_to_remove {
                    members.remove(&cred_key(c));
                }
                for (c, expiry) in members_to_add {
                    members.insert(cred_key(c), *expiry);
                }
                threshold = (new_threshold.numerator, new_threshold.denominator);
                present = true;
            }
            _ => {}
        }
    }

    present.then_some(NextCommitteeData { members, threshold })
}

fn encode_ratify_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    gov: &crate::node::n2c_query::types::GovStateSnapshot,
    enacted: &[(ProposalSnapshot, GovActionId)],
    expired: &[GovActionId],
    delayed: bool,
) {
    // Haskell RatifyState = array(4):
    //   [0] EnactState(array(7))
    //   [1] rsEnacted: Seq GovActionState (plain array)
    //   [2] rsExpired: Set GovActionId (tag(258) + array)
    //   [3] rsDelayed: Bool
    enc.array(4).ok();

    // [0] EnactState = array(7) — reuses the same encoding as the embedded
    // version in encode_gov_state. See lines 991-1059 for the canonical
    // EnactState field order.
    enc.array(7).ok();
    // ensCommittee: StrictMaybe Committee.
    //
    // The POST-ratification committee, not the live one — see
    // `committee_after_enacted`. Reading `gov.committee` here was the same
    // class of bug as #966 (`ensTreasury`) and #994 (`ensCurPParams`): a term
    // of RATIFY's frozen fold accumulator served live (#1020).
    match committee_after_enacted(&gov.committee, enacted) {
        None => {
            enc.array(0).ok(); // SNothing
        }
        Some(next) => {
            enc.array(1).ok(); // SJust
            enc.array(2).ok();
            // `Map (Credential ColdCommitteeRole) EpochNo`, `encodeMap`. The
            // `BTreeMap` is ordered by `(wire tag, hash)`, which puts key
            // credentials first; the ledger puts script credentials first.
            let members: Vec<_> = next.members.iter().collect();
            write_ledger_map(
                enc,
                &members,
                |a, b| cmp_ledger_credential(a.0, b.0),
                |enc, ((cred_type, hash), expiry)| {
                    enc.array(2).ok();
                    enc.u8(*cred_type).ok();
                    enc.bytes(hash).ok();
                    enc.u64(**expiry).ok();
                },
            );
            encode_tagged_rational(enc, next.threshold.0, next.threshold.1);
        }
    }
    // ensConstitution: array(2) [Anchor, StrictMaybe ScriptHash], after the
    // plan's own enactments.
    enc.array(2).ok();
    enc.array(2).ok();
    enc.str(&gov.enact_state.constitution_url).ok();
    enc.bytes(&gov.enact_state.constitution_hash).ok();
    if let Some(ref script) = gov.enact_state.constitution_script {
        enc.bytes(script).ok();
    } else {
        enc.null().ok();
    }
    // ensCurPParams — the pulser's FROZEN params (#994), not the live ones.
    encode_protocol_params_cbor(enc, &gov.enact_cur_pparams);
    // ensPrevPParams
    encode_protocol_params_cbor(enc, &gov.prev_pparams);
    // ensTreasury: RATIFY's last step resets it to `Coin 0`
    // (`Conway/Rules/Ratify.hs` L361), and `mkEnactState` seeds it with zero.
    enc.u64(0).ok();
    // ensWithdrawals: Map (Credential Staking) Coin.
    //
    // Oracle-verified (cardano-ledger `Conway/Governance/Internal.hs`
    // `mkEnactState` / RATIFY's ENACT fold): this resets to empty only once
    // per epoch boundary (`mkEnactState`, called from
    // `setFreshDRepPulsingState`) and ACCUMULATES — via `Map.unionWith (<>)`
    // — every `TreasuryWithdrawals` action accepted during that epoch's
    // ratification pass. It is NOT "only transiently non-empty during
    // ratification"; a client querying `GetRatifyState` at any point in an
    // epoch where a withdrawal was accepted sees it until the next boundary
    // applies it. Previously hardcoded empty here — correct only in the
    // (overwhelmingly common, and therefore easy to mistake for "always")
    // case where no withdrawal is queued; see #966 for the identical trap on
    // `ensTreasury` itself.
    //
    // `enacted` (== the frozen `rsEnacted`/`gov.ratify_enacted`) already
    // carries the full accepted-action list this pass decided on, so no new
    // state is needed: filter it for `TreasuryWithdrawals` and re-key each
    // 29-byte reward account as `Credential Staking` (header bit 0x10 per
    // `dugite_ledger::eras::common::reward_account_to_hash`'s convention:
    // 0xe0/0xe1 = key, 0xf0/0xf1 = script), summing amounts for a credential
    // that appears in more than one accepted action this pass.
    let mut ens_withdrawals: std::collections::BTreeMap<(u8, Vec<u8>), u64> =
        std::collections::BTreeMap::new();
    for (proposal, _gas_id) in enacted {
        if let GovAction::TreasuryWithdrawals { withdrawals, .. } = &proposal.gov_action {
            for (acct, coin) in withdrawals {
                if acct.len() != 29 {
                    continue; // malformed account; defensively skip rather than panic
                }
                let cred_type = if acct[0] & 0x10 != 0 { 1u8 } else { 0u8 };
                let hash = acct[1..29].to_vec();
                *ens_withdrawals.entry((cred_type, hash)).or_insert(0) += coin.0;
            }
        }
    }
    // `ensWithdrawals :: Map (Credential Staking) Coin`, `encodeMap`; the
    // `BTreeMap` key order `(tag, hash)` is not `Ord Credential` (script first).
    let withdrawals: Vec<_> = ens_withdrawals.iter().collect();
    write_ledger_map(
        enc,
        &withdrawals,
        |a, b| cmp_ledger_credential(a.0, b.0),
        |enc, ((cred_type, hash), coin)| {
            enc.array(2).ok();
            enc.u8(*cred_type).ok();
            enc.bytes(hash).ok();
            enc.u64(**coin).ok();
        },
    );
    // ensPrevGovActionIds: GovRelation StrictMaybe = array(4)
    enc.array(4).ok();
    for root in &gov.enact_state.prev_gov_action_ids {
        if let Some((tx_id, action_index)) = root {
            enc.array(1).ok(); // SJust
            enc.array(2).ok();
            enc.bytes(tx_id).ok();
            enc.u32(*action_index).ok();
        } else {
            enc.array(0).ok(); // SNothing
        }
    }

    // [1] rsEnacted: `Seq (GovActionState era)` — a plain array, no tag 258,
    // and each element is JUST the `GovActionState`.
    //
    // dugite used to wrap every element in an `array(2) [GovActionState,
    // GovActionId]`. That pair does not exist upstream, and the id is already
    // `gasId`, field [0] of the record — so it was both wrong and duplicated.
    // cardano-cli fails the whole reply with
    //
    //     Size mismatch when decoding Record RecD. Expected 7, but found 2.
    //
    // reading the wrapper where the 7-field record should start (#993).
    //
    // Unreachable until `rsEnacted` is non-empty, which is only true during the
    // epoch BEFORE something enacts — so every test and every preview sample
    // took the empty path and the arm was dead. `GetRatifyState` was therefore
    // undecodable exactly when it has something to say.
    //
    // `Seq` is written by `encodeSeq` (`Encoder.hs` L512-514): definite up to
    // 23 elements, indefinite above.
    let enacted_indef = open_variable_array(enc, enacted.len());
    for (proposal, _gas_id) in enacted {
        // `gasId` is encoded from the proposal itself, so the separate id is
        // not read here; it stays in the tuple because callers key on it.
        encode_gov_action_state(enc, proposal);
    }
    close_if_indefinite(enc, enacted_indef);
    // [2] rsExpired: Set of GovActionId (tag(258) + array per Haskell Set encoding)
    // `Set GovActionId`: ascending by (TxId, GovActionIx) — `Ord GovActionId`.
    let mut expired: Vec<&GovActionId> = expired.iter().collect();
    expired.sort_by(|a, b| (&a.tx_id, a.action_index).cmp(&(&b.tx_id, b.action_index)));
    let expired_indef = open_tagged_set(enc, expired.len());
    for action_id in expired {
        enc.array(2).ok();
        enc.bytes(&action_id.tx_id).ok();
        enc.u32(action_id.action_index).ok();
    }
    close_if_indefinite(enc, expired_indef);
    // [3] rsDelayed
    enc.bool(delayed).ok();
}

// ─── Relay encoding ───────────────────────────────────────────────────────────

/// `ToCBOR LedgerRelayAccessPoint` (ouroboros-network 2.1.1.0
/// `PeerSelection/RelayAccessPoint.hs` L245-267):
///
/// - a domain with a port: `[0, port, domain]`
/// - an IPv4 address: `[1, port, [_ 4 octets]]` (`IP.fromIPv4`)
/// - an IPv6 address: `[2, port, [_ 8 groups of 16 bits]]` (`IP.fromIPv6`)
/// - a domain for an SRV lookup: `[3, domain]`
///
/// The addresses are Haskell lists of `Int`, and `ToCBOR [a]` has no definite form.
fn encode_ledger_relay(enc: &mut minicbor::Encoder<&mut Vec<u8>>, relay: &RelayAccessPoint) {
    match relay {
        RelayAccessPoint::Domain { name, port } => {
            enc.array(3).ok();
            enc.u8(0).ok();
            enc.u16(*port).ok();
            enc.bytes(name.as_bytes()).ok();
        }
        RelayAccessPoint::Address(addr) => {
            let (tag, parts): (u8, Vec<u16>) = match addr.ip() {
                std::net::IpAddr::V4(ip) => (1, ip.octets().map(u16::from).to_vec()),
                std::net::IpAddr::V6(ip) => (2, ip.segments().to_vec()),
            };
            enc.array(3).ok();
            enc.u8(tag).ok();
            enc.u16(addr.port()).ok();
            enc.begin_array().ok();
            for part in parts {
                enc.u16(part).ok();
            }
            enc.end().ok();
        }
        RelayAccessPoint::SrvDomain { name } => {
            enc.array(2).ok();
            enc.u8(3).ok();
            enc.bytes(name.as_bytes()).ok();
        }
    }
}

/// Encode a relay in the standard PoolParams relay encoding.
///
/// `LedgerPeerSnapshot` has its own, `encode_ledger_relay`.
fn encode_relay_cbor(enc: &mut minicbor::Encoder<&mut Vec<u8>>, relay: &RelaySnapshot) {
    match relay {
        RelaySnapshot::SingleHostAddr { port, ipv4, ipv6 } => {
            enc.array(4).ok();
            enc.u32(0).ok();
            match port {
                Some(p) => {
                    enc.u16(*p).ok();
                }
                None => {
                    enc.null().ok();
                }
            }
            match ipv4 {
                Some(ip) => {
                    enc.bytes(ip).ok();
                }
                None => {
                    enc.null().ok();
                }
            }
            match ipv6 {
                Some(ip) => {
                    enc.bytes(ip).ok();
                }
                None => {
                    enc.null().ok();
                }
            }
        }
        RelaySnapshot::SingleHostName { port, dns_name } => {
            enc.array(3).ok();
            enc.u32(1).ok();
            match port {
                Some(p) => {
                    enc.u16(*p).ok();
                }
                None => {
                    enc.null().ok();
                }
            }
            enc.str(dns_name).ok();
        }
        RelaySnapshot::MultiHostName { dns_name } => {
            enc.array(2).ok();
            enc.u32(2).ok();
            enc.str(dns_name).ok();
        }
    }
}

// ─── SnapShot encoding ────────────────────────────────────────────────────────

/// A `VMap (KeyHash StakePool) Likelihood`: pool id to an indefinite array of float32 log-weights.
/// Shared by `likelihoodsNM` and the `Pulsing` arm's `rewLikelihoods`, which are the same type.
fn encode_likelihood_map(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    likelihoods: &[(Vec<u8>, Vec<f32>)],
) {
    write_ledger_map(
        enc,
        likelihoods,
        |a, b| cmp_key_hash(&a.0, &b.0),
        |enc, (pool_id, weights)| {
            enc.bytes(pool_id).ok();
            // Indefinite array of float32 — NOT definite.
            enc.begin_array().ok();
            for w in weights {
                enc.f32(*w).ok();
            }
            enc.end().ok();
        },
    );
}

/// Encode a single Cardano `SnapShot`.
///
/// ```text
/// SnapShot = array(2)
///   [0] activeStake        Map< array(2)[cred_tag, hash28] , array(2)[swdStake, swdDelegation] >
///   [1] stakePoolsSnapShot Map< pool_id28 , array(11) >
/// ```
///
/// and each `stakePoolsSnapShot` value is
///
/// ```text
///   [0] stake                     Coin
///   [1] stakeRatio                tag(30) array(2)[num, den]   -- lowest terms
///   [2] selfDelegatedOwners       tag(258) array of hash28
///   [3] selfDelegatedOwnersStake  Coin
///   [4] vrf                       bytes(32)
///   [5] blsKey                    StrictMaybe BlsKeyState: array(0) when absent
///   [6] pledge                    Coin
///   [7] cost                      Coin
///   [8] margin                    tag(30) array(2)[num, den]   -- lowest terms
///   [9] numDelegators             uint
///   [10] accountId                array(2)[0|1, hash28]
/// ```
///
/// **cardano-node 11.2.x form.** `[5] blsKey` is `spssBlsKey`, added in
/// cardano-ledger-core 1.22.0.0: cardano-node 11.2.x writes `encodeListLen 11`
/// (`State/SnapShots.hs` L280-294 at rev 95b369053fd3) with NO protocol-version
/// or era gate. This was verified against a REAL cardano-node 11.2.2, not only
/// the source: its snapshot pools are `array(11)` with `array(0)` at `[5]`
/// (`dugite-serialization/tests/fixtures/cardano_node_11_2_2_devnet_epoch4_new_epoch_state.cbor`,
/// pinned byte for byte by `snapshots_bytes_match_a_real_cardano_node_capture`).
/// dugite tracks no BLS keys (a key can only be registered from Dijkstra), so
/// every pool answers `SNothing`, which `encodeStrictMaybe` writes as `array(0)` =
/// `0x80`. The 10-field layout described below is the cardano-node 11.0.1 capture;
/// a 11.0.1 client decoding `array(11)` here fails its
/// `decodeRecordNamedT "StakePoolSnapShot" (const 10)` size check. The snapshots
/// themselves are wrapped by [`encode_snapshots`].
///
/// **HOW THIS SHAPE WAS ESTABLISHED, because it cannot be read off cardano-ledger.**
/// dugite previously emitted `array(3)[stake_map, delegation_map, pool_params_map]` with
/// `PoolParams(9)` values, which made `query ledger-state` undecodable IN ITS ENTIRETY —
/// `SnapShots` is `array(4)[mark, set, go, fee]`, so one wrong element in the first
/// snapshot desynchronises everything after it, and cardano-cli then exits 0 while
/// printing a raw-CBOR diagnostic dump instead of JSON.
///
/// For the 11.0.1 shape, cardano-ledger master was NOT the oracle: cardano-node 11.0.1
/// pins CHaP at 2026-05-02 and master's records had moved on, so aligning to it would
/// have produced a second wrong answer. (The 11.2.x shape above is the one that moved
/// to master's, and it was confirmed against a real 11.2.2 node.) The 11.0.1
/// running node's own N2C socket was proxied to capture its reply bytes, and each CBOR
/// position was matched against the field NAMES that cardano-cli renders from the SAME
/// reply — values pinning the mapping unambiguously:
///
/// ```text
///   stake 16200592179844308   stakeRatio 4050148044961077/6750353029036205 (= 0.6)
///   numDelegators 12          margin 0/1        pledge 0    cost 0
///   vrf 7e07d1b3…             accountId keyHash d7cab9a6…
/// ```
///
/// Two consequences worth keeping: the per-credential delegation map did not disappear,
/// it MERGED into each stake entry (`swdStake` + `swdDelegation`); and the ratio is
/// reduced, because Haskell `Rational` is always normalised.
/// Encode `NonMyopic = array(2) [likelihoodsNM, rewardPotNM]` (#1067).
///
/// ```haskell
/// instance EncCBOR NonMyopic where
///   encCBOR nm@(NonMyopic _ _) =
///     let NonMyopic {likelihoodsNM, rewardPotNM} = nm
///      in encodeListLen 2 <> encCBOR likelihoodsNM <> encCBOR rewardPotNM
/// ```
///
/// Three shape decisions, all pinned to a cardano-node 11.0.1 wire capture
/// rather than inferred from the derivation — see
/// `non_myopic_bytes_match_a_cardano_node_11_0_1_capture`:
///
/// * `likelihoodsNM` is a **definite** `map(N)` for N <= 23 (`encodeMap`'s
///   threshold, #930/#932), keys `bstr(28)`.
/// * each `Likelihood` is an **INDEFINITE** `0x9f … 0xff` array.
///   `variableListLenEncoding` switches above 23 elements and a `Likelihood`
///   always has 100, so definite `0x98 0x64` — which is what
///   `deriving EncCBOR` off `StrictSeq` looks like it should give — would be
///   wrong (#938).
/// * each `LogWeight` is CBOR `0xfa` float32, unconditionally.
///   `EncCBOR Float = encodeFloat`, a distinct primitive from `encodeFloat16`
///   with no shortest-form or half-precision branching, so this holds at every
///   magnitude.
pub(crate) fn encode_non_myopic(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    nm: &crate::node::n2c_query::types::NonMyopicSnapshot,
) {
    enc.array(2).ok();

    // [0] likelihoodsNM — a `VMap`, written by `encodeVMap` =
    // `variableMapLenEncoding` (`Encoder.hs` L430-444, `EncCBOR.hs` L330-334;
    // `Shelley/PoolRank.hs` L231-250): definite up to 23 pools, `bf .. ff` above.
    encode_likelihood_map(enc, &nm.likelihoods);

    // [1] rewardPotNM
    enc.u64(nm.reward_pot).ok();
}

/// `EncCBOR Coin`: an `Integer`, with a sign. cborg writes one that no head can hold as a bignum
/// (`encodeInteger`).
fn encode_coin(enc: &mut minicbor::Encoder<&mut Vec<u8>>, coin: i128) {
    match minicbor::data::Int::try_from(coin) {
        Ok(coin) => {
            enc.int(coin).ok();
        }
        Err(_) => {
            let negative = coin < 0;
            let magnitude = if negative { !coin } else { coin };
            let bytes = magnitude.to_be_bytes();
            let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
            enc.tag(minicbor::data::Tag::new(if negative { 3 } else { 2 }))
                .ok();
            enc.bytes(&bytes[zeros..]).ok();
        }
    }
}

/// Encode `SnapShots` as cardano-node 12.0.1 writes it, in every era and for every version of
/// the protocol: `array(4)[Mark, Set, Go, fee]` with each snapshot wrapped
/// (cardano-ledger-core 12.0.1 `State/SnapShots.hs` L417-426, L489-497, L563-570):
///
/// ```text
/// MarkSnapShot = array(4) [SnapShot, msEpochNo, msLeiosCommitteeSize :: Word16, msLeiosMaxKeyAge]
/// SetSnapShot  = array(2) [SnapShot, LeiosCommittee]
/// GoSnapShot   = array(1) [SnapShot]
/// ```
///
/// `msEpochNo` is the epoch at the beginning of which the mark was taken: the current epoch, or 0
/// up to the first boundary of Shelley. Before Dijkstra the committee size and the age are 0 and
/// the `LeiosCommittee` is empty. The mark pool distribution is not serialised upstream.
/// cardano-node 11.2 has no `msLeiosMaxKeyAge`, so cardano-cli 11.2.4 reads neither node's reply.
pub(crate) fn encode_snapshots(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    mark: &SnapshotStakeData,
    set: &SnapshotStakeData,
    go: &SnapshotStakeData,
    fee: i128,
) {
    enc.array(4).ok();
    // MarkSnapShot
    enc.array(4).ok();
    encode_snap_shot(enc, mark);
    enc.u64(mark.epoch).ok();
    enc.u16(mark.leios.committee_size).ok();
    enc.u32(mark.leios.max_key_age).ok();
    // SetSnapShot
    enc.array(2).ok();
    encode_snap_shot(enc, set);
    encode_leios_seats(enc, &set.leios.committee);
    // GoSnapShot
    enc.array(1).ok();
    encode_snap_shot(enc, go);
    encode_coin(enc, fee);
}

pub(crate) fn encode_snap_shot(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    snap: &SnapshotStakeData,
) {
    enc.array(2).ok();

    // [0] activeStake: Map<Credential, [stake, pool]>
    //
    // A Haskell `Map` is written in KEY order, and `Credential` derives `Ord` with
    // `ScriptHashObj` before `KeyHashObj` (`Credential.hs` L98-101 at rev
    // 95b369053fd3), then by hash bytes. The entries come from a hash map in no
    // particular order, so they are sorted here: a live dugite follower and a real
    // cardano-node 11.2.2 on the same chain at the same epoch held the same 20
    // entries in different order, which made the `SnapShots` bytes differ.
    let mut stake_entries: Vec<&(u8, [u8; 28], u64, [u8; 28])> =
        snap.stake_entries.iter().collect();
    stake_entries.sort_by(|a, b| (a.0 != 1, &a.1).cmp(&(b.0 != 1, &b.1)));
    // `ActiveStake` is a `VMap` newtype deriving `EncCBOR` (`State/Stake.hs` L146-149,
    // cardano-ledger 95b369053fd3), and `EncCBOR (VMap ..) = encodeVMap encCBOR encCBOR`
    // (`EncCBOR.hs` L330-334): `variableMapLenEncoding`, definite up to 23 entries and
    // indefinite (`bf .. ff`) above (`Encoder.hs` L433-443). The pool map below is a
    // `VMap` too (`ssStakePoolsSnapShot`, `SnapShots.hs` L323, encoded at L337-339).
    let stake_indefinite = stake_entries.len() > ENCODE_MAP_DEFINITE_MAX;
    if stake_indefinite {
        enc.begin_map().ok();
    } else {
        enc.map(stake_entries.len() as u64).ok();
    }
    for (cred_type, cred_hash, lovelace, pool_id) in stake_entries {
        // Credential is a RECORD, not a 29-byte blob: array(2)[tag, hash28].
        enc.array(2).ok();
        enc.u8(*cred_type).ok();
        enc.bytes(cred_hash).ok();
        // Value: array(2)[swdStake, swdDelegation]
        enc.array(2).ok();
        enc.u64(*lovelace).ok();
        enc.bytes(pool_id).ok();
    }
    if stake_indefinite {
        enc.end().ok();
    }

    // [1] stakePoolsSnapShot: Map<pool_id, array(11)> — in `KeyHash` order (bytes).
    let mut pool_entries: Vec<_> = snap.pool_entries.iter().collect();
    pool_entries.sort_by(|a, b| a.pool_id.cmp(&b.pool_id));
    let pools_indefinite = pool_entries.len() > ENCODE_MAP_DEFINITE_MAX;
    if pools_indefinite {
        enc.begin_map().ok();
    } else {
        enc.map(pool_entries.len() as u64).ok();
    }
    for pe in pool_entries {
        enc.bytes(&pe.pool_id).ok();
        encode_stake_pool_snap_shot(enc, pe);
    }
    if pools_indefinite {
        enc.end().ok();
    }
}

/// `StakePoolSnapShot` — `array(11)`, cardano-ledger 95b369053fd3 `State/SnapShots.hs`
/// L280-294. Shared by the `SnapShots` encoder and the `Pulsing` arm of `nesRu`, whose
/// `poolPs` is the same record.
fn encode_stake_pool_snap_shot(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pe: &crate::node::n2c_query::types::PoolSnapshotEntry,
) {
    enc.array(11).ok();
    enc.u64(pe.stake).ok();
    encode_reduced_rational(enc, pe.ratio_num, pe.ratio_den);
    // spssSelfDelegatedOwners :: Set (KeyHash Staking) (`SnapShots.hs` L189, L286).
    // `EncCBOR (Set a) = encodeSet encCBOR` (`EncCBOR.hs` L321-322), which at
    // version >= 9 is tag 258 then `variableListLenEncoding`: a definite array up
    // to 23 elements and an indefinite one (`9f .. ff`) above (`Encoder.hs`
    // L458-491, cardano-ledger 95b369053fd3). A `Set` is written in key order.
    let mut owners: Vec<&Vec<u8>> = pe.self_delegated_owners.iter().collect();
    owners.sort();
    enc.tag(minicbor::data::Tag::new(258)).ok();
    let owners_indefinite = open_variable_array(enc, owners.len());
    for o in owners {
        enc.bytes(o).ok();
    }
    close_if_indefinite(enc, owners_indefinite);
    enc.u64(pe.self_delegated_owners_stake).ok();
    enc.bytes(&pe.vrf_keyhash).ok();
    encode_bls_key_state(enc, &pe.bls_key); // spssBlsKey
    enc.u64(pe.pledge).ok();
    enc.u64(pe.cost).ok();
    encode_rational(enc, pe.margin_num, pe.margin_den);
    enc.u64(pe.num_delegators).ok();
    enc.array(2).ok();
    enc.u8(u8::from(pe.account_is_script)).ok();
    enc.bytes(&pe.account_hash28).ok();
}

/// `Rational` / `UnitInterval` = tag(30) array(2)[numerator, denominator].
fn encode_rational(enc: &mut minicbor::Encoder<&mut Vec<u8>>, num: u64, den: u64) {
    enc.tag(minicbor::data::Tag::new(30)).ok();
    enc.array(2).ok();
    enc.u64(num).ok();
    enc.u64(if den == 0 { 1 } else { den }).ok();
}

// ─── Debug query encoding ─────────────────────────────────────────────────────

/// Encode `DebugEpochState` (tag 8) as the Haskell `EpochState` CBOR structure.
///
/// Haskell `EpochState` is a 4-element positional record:
/// ```text
/// array(4) [
///   ChainAccountState,   -- array(2) [treasury, reserves]
///   LedgerState,         -- simplified placeholder (CBOR-skippable)
///   SnapShots,           -- array(4) [Mark array(3), Set array(2), Go array(1), fee] (see `encode_snapshots`)
///   NonMyopic,           -- array(2) [likelihoods_map, reward_pot_coin]
/// ]
/// ```
///
/// References:
///   `cardano-ledger / eras/shelley/impl/src/Cardano/Ledger/Shelley/LedgerState/Types.hs`
///   `encCBOR (EpochState acnt ls ss nm) = ... encodeListLen 4 <> ...`
/// Encode `LedgerState = array(3)[CertState, UTxOState, lsLastEbAnnouncement]` (#1027).
///
/// Haskell's encoder writes `lsCertState` BEFORE `lsUTxOState` — "encode
/// delegation state first to improve sharing", `encCBOR LedgerState{..} =
/// encodeListLen 3 <> encCBOR lsCertState <> encCBOR lsUTxOState <> ..` — the
/// REVERSE of the record's own field declaration order. Getting this order
/// backwards is invisible if you infer wire order from the Haskell type
/// definition instead of the `EncCBOR` instance itself.
///
/// `CertState = array(3)[VState, PState, DState]`. `UTxOState = array(6)`
/// — a field (`utxosInstantStake`) was added between `utxosGovState` and
/// `utxosDonation` since this encoder was last written; the previous
/// `array(5)` shape (missing that field, AND with `utxosGovState` itself as
/// a bare `array(0)` placeholder) is why `cardano-cli conway query
/// ledger-state` could not decode this response at all (#1027, P1).
///
/// Every sub-field this codebase does not independently track — the raw
/// UTxO map, the VRF-hash dedup registry, per-credential account balances,
/// genesis delegations, MIR pots, pending pool re-registrations, the
/// instant-stake index, the dormant-epoch counter — is emitted
/// structurally-correct-but-EMPTY. For `utxosUtxo` specifically this is not
/// a simplification: real `cardano-node` answers `DebugEpochState`/
/// `DebugNewEpochState` from an `ExtLedgerState` whose ledger tables were
/// never loaded (`QFNoTables` in `ouroboros-consensus-cardano`'s
/// `Shelley/Ledger/Query.hs`), so the UTxO map is unconditionally EMPTY in
/// the real wire reply too, regardless of how large the live UTxO set is.
///
/// Oracle-verified against cardano-ledger `a88b60bdcf3248dfe5a2f9372c188c399233f479`
/// (the SHA already pinned in `tests/conformance/upstream/sources.toml`):
/// `eras/shelley/impl/.../LedgerState/Types.hs` (LedgerState, UTxOState),
/// `eras/conway/impl/.../Conway/State/{CertState,VState}.hs` (CertState,
/// VState, CommitteeState), `libs/cardano-ledger-core/.../State/CertState.hs`
/// (PState, DState, InstantaneousRewards).
fn encode_ledger_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    gov: &crate::node::n2c_query::types::GovStateSnapshot,
    retiring: &[(Vec<u8>, u64)],
    dreps: &[crate::node::n2c_query::types::DRepSnapshot],
    committee: &crate::node::n2c_query::types::CommitteeSnapshot,
    gen_delegs: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
    detail: &crate::node::n2c_query::types::LedgerStateDetail,
) {
    // `[lsCertState, lsUTxOState, lsLastEbAnnouncement]` (cardano-ledger 12.0.1
    // `LedgerState/Types.hs` L509-513), whatever the era.
    enc.array(3).ok();

    // ── [0] CertState = array(3)[VState, PState, DState] ──
    enc.array(3).ok();

    // VState = array(3)[vsDReps, vsCommitteeState, vsNumDormantEpochs]
    enc.array(3).ok();
    // vsDReps: Map<Credential,DRepState> — the SAME shape `GetDRepState`
    // (tag 25) answers from, so this cannot drift from that query.
    encode_drep_state(enc, dreps);
    encode_vstate_committee_state(enc, committee);
    // vsNumDormantEpochs :: EpochNo
    enc.u64(detail.num_dormant_epochs).ok();

    // PState = array(5)[psVRFKeyHashes, psStakePools, psFutureStakePoolParams, psRetiring,
    // psBlsKeyHashes] (cardano-ledger 12.0.1 `State/CertState.hs` L272-274)
    enc.array(5).ok();
    encode_vrf_key_hashes(enc, &detail.vrf_key_hashes); // psVRFKeyHashes
    encode_stake_pool_states(enc, &detail.stake_pools); // psStakePools
    encode_pool_params_map(enc, &detail.future_pool_params); // psFutureStakePoolParams
                                                             // psRetiring — REAL data, same source GetPoolState (tag 19) uses
    encode_pool_id_u64_map(enc, retiring);
    let mut hashes = detail.bls_key_hashes.clone();
    hashes.sort_unstable();
    let indefinite = open_tagged_set(enc, hashes.len());
    for hash in &hashes {
        enc.bytes(hash).ok();
    }
    close_if_indefinite(enc, indefinite);

    // DState = array(4)[dsAccounts, dsFutureGenDelegs, dsGenDelegs, dsIRewards]
    enc.array(4).ok();
    encode_accounts(enc, &detail.accounts); // dsAccounts (ConwayAccounts)
    encode_future_gen_delegs(enc, &detail.future_gen_delegs); // dsFutureGenDelegs

    // dsGenDelegs — REAL data: Map<genesis_key_hash(28) -> GenDelegPair>,
    // where `GenDelegPair = array(2)[delegate_key_hash(28), vrf_key_hash(32)]`.
    // A real cardano-node answers with the full map (7 entries on preview);
    // this was previously hardcoded `map(0)`.
    encode_gen_delegs(enc, gen_delegs);
    encode_instantaneous_rewards(enc, &detail.instantaneous_rewards); // dsIRewards

    // ── [1] UTxOState = array(6)[utxosUtxo, utxosDeposited, utxosFees, utxosGovState, utxosInstantStake, utxosDonation] ──
    enc.array(6).ok();
    enc.map(0).ok(); // utxosUtxo — empty; matches the REAL cardano-node answer for these two debug queries (QFNoTables)
    encode_coin(enc, detail.deposited); // utxosDeposited
    encode_coin(enc, detail.fees); // utxosFees
    encode_gov_state(enc, gov); // utxosGovState = ConwayGovState = array(7) — REAL data (#1027), shared with GetGovState (tag 24)
    encode_instant_stake(enc, &detail.instant_stake); // utxosInstantStake
    encode_coin(enc, detail.donation); // utxosDonation

    // ── [2] lsLastEbAnnouncement, `StrictMaybe EbAnnouncement` (`State/Leios.hs` L152-158) ──
    match &detail.last_eb_announcement {
        Some(eb) => {
            enc.array(1).ok();
            enc.array(4).ok();
            enc.array(2).ok();
            enc.bytes(eb.announcement.hash.as_ref()).ok();
            enc.u32(eb.announcement.size).ok();
            enc.u64(eb.slot.0).ok();
            enc.bytes(eb.header_hash.as_ref()).ok();
            enc.bool(eb.is_applied).ok();
        }
        None => {
            enc.array(0).ok();
        }
    }
}

/// `InstantaneousRewards = array(4)[iRReserves, iRTreasury, deltaReserves, deltaTreasury]`
/// (`State/CertState.hs` L409-411, cardano-ledger 8af7a3a915). Conway has no MIR certificates
/// but keeps what the last Babbage epoch left pending.
fn encode_instantaneous_rewards(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pending: &crate::node::n2c_query::types::InstantaneousRewardsSnapshot,
) {
    enc.array(4).ok();
    for rewards in [&pending.reserves, &pending.treasury] {
        write_ledger_map(
            enc,
            rewards,
            |a, b| cmp_ledger_credential_parts(a.0, &a.1, b.0, &b.1),
            |enc, (credential_type, hash, coin)| {
                enc.array(2).ok();
                enc.u8(*credential_type).ok();
                enc.bytes(hash).ok();
                encode_integer(enc, *coin);
            },
        );
    }
    encode_integer(enc, pending.delta_reserves);
    encode_integer(enc, pending.delta_treasury);
}

/// An `Integer`, as `encodeInteger` writes it: a bignum only beyond 64 bits.
fn encode_integer(enc: &mut minicbor::Encoder<&mut Vec<u8>>, value: i128) {
    if let Ok(int) = minicbor::data::Int::try_from(value) {
        enc.int(int).ok();
        return;
    }
    let (tag, magnitude) = if value < 0 {
        (3, (-1 - value).unsigned_abs())
    } else {
        (2, value.unsigned_abs())
    };
    enc.tag(minicbor::data::Tag::new(tag)).ok();
    let bytes = magnitude.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    enc.bytes(&bytes[start..]).ok();
}

/// `DState.dsAccounts :: ConwayAccounts` — `Map (Credential Staking) ConwayAccountState`.
///
/// cardano-ledger rev 95b369053fd3, `Conway/State/Account.hs` L127-134:
///
/// ```haskell
/// encCBOR ConwayAccountState {..} = encodeListLen 4
///   <> encCBOR casBalance <> encCBOR casDeposit
///   <> encodeNullMaybe encCBOR casStakePoolDelegation
///   <> encodeNullMaybe encCBOR casDRepDelegation
/// ```
///
/// and L164, `newtype ConwayAccounts = ConwayAccounts { caStates :: Map .. }`
/// deriving `EncCBOR` — the bare map, `encodeMap`.
fn encode_accounts(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    accounts: &[crate::node::n2c_query::types::LedgerAccountEntry],
) {
    write_ledger_map(
        enc,
        accounts,
        |a, b| {
            cmp_ledger_credential_parts(
                a.credential_type,
                &a.credential_hash,
                b.credential_type,
                &b.credential_hash,
            )
        },
        |enc, a| {
            enc.array(2).ok();
            enc.u8(a.credential_type).ok();
            enc.bytes(&a.credential_hash).ok();
            enc.array(4).ok();
            enc.u64(a.balance).ok();
            enc.u64(a.deposit).ok();
            match &a.pool {
                Some(pool) => enc.bytes(pool).ok(),
                None => enc.null().ok(),
            };
            match &a.drep {
                None => {
                    enc.null().ok();
                }
                Some((drep_type, Some(hash))) => {
                    enc.array(2).ok();
                    enc.u8(*drep_type).ok();
                    enc.bytes(hash).ok();
                }
                Some((drep_type, None)) => {
                    enc.array(1).ok();
                    enc.u8(*drep_type).ok();
                }
            }
        },
    );
}

/// `PState.psVRFKeyHashes :: Map (VRFVerKeyHash StakePoolVRF) (NonZero Word64)`.
fn encode_vrf_key_hashes(enc: &mut minicbor::Encoder<&mut Vec<u8>>, entries: &[(Vec<u8>, u64)]) {
    write_ledger_map(
        enc,
        entries,
        |a, b| a.0.cmp(&b.0),
        |enc, (vrf, count)| {
            enc.bytes(vrf).ok();
            enc.u64(*count).ok();
        },
    );
}

/// `PState.psStakePools :: Map (KeyHash StakePool) StakePoolState`.
///
/// cardano-ledger rev 95b369053fd3, `State/StakePool.hs` L220-234: an
/// eleven-field record, in this order: `spsVrf`, `spsBlsKey` (`StrictMaybe`),
/// `spsPledge`, `spsCost`, `spsMargin`, `spsAccountId` (a `Credential Staking`),
/// `spsOwners` (`Set`), `spsRelays` (`StrictSeq`), `spsMetadata` (`StrictMaybe`),
/// `spsDeposit`, `spsDelegators` (`Set (Credential Staking)`).
fn encode_stake_pool_states(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pools: &[crate::node::n2c_query::types::LedgerStakePoolState],
) {
    write_ledger_map(
        enc,
        pools,
        |a, b| cmp_key_hash(&a.params.pool_id, &b.params.pool_id),
        |enc, pool| {
            let p = &pool.params;
            enc.bytes(&p.pool_id).ok();
            enc.array(11).ok();
            enc.bytes(&p.vrf_keyhash).ok(); // spsVrf
            encode_bls_key_state(enc, &p.bls_key); // spsBlsKey
            enc.u64(p.pledge).ok();
            enc.u64(p.cost).ok();
            encode_tagged_rational(enc, p.margin_num, p.margin_den);
            encode_account_id(enc, &p.reward_account); // spsAccountId
            encode_owners_and_relays(enc, p); // spsOwners, spsRelays
                                              // spsMetadata: `StrictMaybe PoolMetadata`, `array(0)` / `array(1)[array(2)[url, hash]]`.
            if let (Some(url), Some(hash)) = (&p.metadata_url, &p.metadata_hash) {
                enc.array(1).ok();
                enc.array(2).ok();
                enc.str(url).ok();
                enc.bytes(hash).ok();
            } else {
                enc.array(0).ok();
            }
            enc.u64(pool.deposit).ok(); // spsDeposit
            encode_credential_set(enc, &pool.delegators); // spsDelegators
        },
    );
}

/// `Map (KeyHash StakePool) QueryResultStakePoolState` (cardano-ledger 12.0.1
/// `Api/State/Query.hs` L558-704): flat records of 14 fields. What a pool may lack is `null`
/// (`encodeNullStrictMaybe`), unlike in the ledger state.
fn encode_queried_stake_pool_states(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pools: &[crate::node::n2c_query::types::QueriedStakePoolState],
    with_delegators: bool,
) {
    write_ledger_map(
        enc,
        pools,
        |a, b| cmp_key_hash(&a.pool.params.pool_id, &b.pool.params.pool_id),
        |enc, queried| {
            let p = &queried.pool.params;
            enc.bytes(&p.pool_id).ok();
            enc.array(14).ok();
            enc.bytes(&p.vrf_keyhash).ok();
            if let Some(RegisteredBlsKey::Active {
                public_key,
                registered_in,
            }) = &p.bls_key
            {
                enc.array(2).ok();
                enc.bytes(public_key).ok();
                enc.u64(registered_in.0).ok();
            } else {
                enc.null().ok();
            }
            enc.u64(p.pledge).ok();
            enc.u64(p.cost).ok();
            encode_tagged_rational(enc, p.margin_num, p.margin_den);
            encode_account_id(enc, &p.reward_account);
            encode_owners_and_relays(enc, p);
            if let (Some(url), Some(hash)) = (&p.metadata_url, &p.metadata_hash) {
                enc.array(2).ok();
                enc.str(url).ok();
                enc.bytes(hash).ok();
            } else {
                enc.null().ok();
            }
            enc.u64(queried.pool.deposit).ok();
            enc.u64(queried.pool.delegators.len() as u64).ok();
            if with_delegators {
                encode_credential_set(enc, &queried.pool.delegators);
            } else {
                enc.null().ok();
            }
            match queried.retiring {
                Some(epoch) => enc.u64(epoch).ok(),
                None => enc.null().ok(),
            };
            match &queried.future_params {
                Some(params) => encode_pool_params(enc, params),
                None => {
                    enc.null().ok();
                }
            }
        },
    );
}

/// `utxosInstantStake :: ConwayInstantStake` — a bare `Map (Credential Staking) (CompactForm Coin)`
/// (`Conway/State/Stake.hs` L48-50, `newtype .. deriving EncCBOR`).
fn encode_instant_stake(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    entries: &[(u8, [u8; 28], u64)],
) {
    write_ledger_map(
        enc,
        entries,
        |a, b| cmp_ledger_credential_parts(a.0, &a.1, b.0, &b.1),
        |enc, (cred_type, hash, stake)| {
            enc.array(2).ok();
            enc.u8(*cred_type).ok();
            enc.bytes(hash).ok();
            enc.u64(*stake).ok();
        },
    );
}

/// `Map (KeyHash GenesisRole) GenDelegPair`: `encodeMap` (the genesis config is
/// written at `shelleyProtVer`, version 2, which already uses the variable
/// header), ascending genesis key hash.
fn encode_gen_delegs(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    gen_delegs: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
) {
    write_ledger_map(
        enc,
        gen_delegs,
        |a, b| cmp_key_hash(&a.0, &b.0),
        |enc, (genesis_hash, delegate_hash, vrf_hash)| {
            enc.bytes(genesis_hash).ok();
            enc.array(2).ok();
            enc.bytes(delegate_hash).ok();
            enc.bytes(vrf_hash).ok();
        },
    );
}

/// `Map FutureGenDeleg GenDelegPair`, ascending by slot, then genesis key hash
/// (`State/CertState.hs` L106-118, cardano-ledger 8af7a3a915). Conway has no certificate that
/// adds one, but the fork keeps those of the last Babbage slots until their slot comes.
fn encode_future_gen_delegs(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    future_gen_delegs: &[crate::node::n2c_query::types::FutureGenDelegSnapshot],
) {
    write_ledger_map(
        enc,
        future_gen_delegs,
        |a, b| (a.slot, &a.genesis_key_hash).cmp(&(b.slot, &b.genesis_key_hash)),
        |enc, waiting| {
            enc.array(2).ok();
            enc.u64(waiting.slot).ok();
            enc.bytes(&waiting.genesis_key_hash).ok();
            enc.array(2).ok();
            enc.bytes(&waiting.delegate_key_hash).ok();
            enc.bytes(&waiting.vrf_key_hash).ok();
        },
    );
}

/// Encode `VState.vsCommitteeState` — a BARE `Map<Credential
/// ColdCommitteeRole, CommitteeAuthorization>` (newtype-derived from `Map`,
/// no array wrapper). Genuinely a DIFFERENT type from `ConwayGovState`'s
/// `Committee` (`array(2)[Map<ColdCred,EpochNo>, threshold]`, already
/// implemented in [`encode_gov_state`]) — do not conflate them.
///
/// `CommitteeAuthorization` is a 2-constructor sum:
///   `CommitteeHotCredential cred    -> array(2)[0, hotCred]`
///   `CommitteeMemberResigned anchor -> array(2)[1, StrictMaybe Anchor]`
///
/// Members whose hot key was never authorized (`hot_status == 1`,
/// `MemberNotAuthorized`) have no `CommitteeAuthorization` constructor to
/// map to and are simply ABSENT from this map — an absent entry is
/// indistinguishable on the wire from "never seen", so this is a value
/// simplification, not a decode hazard.
///
/// The map is the whole committee state, so it also holds the entries of
/// credentials outside the live committee (`state_only`): GOVCERT records a
/// hot key or a resignation for a potential member of a pending
/// `UpdateCommittee` too.
fn encode_vstate_committee_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    committee: &crate::node::n2c_query::types::CommitteeSnapshot,
) {
    let entries: Vec<_> = committee
        .members
        .iter()
        .chain(committee.state_only.iter())
        .filter(|m| m.hot_status == 0 || m.hot_status == 2)
        .collect();
    // `csCommitteeCreds :: Map (Credential ColdCommitteeRole) CommitteeAuthorization`,
    // `encodeMap`.
    write_ledger_map(
        enc,
        &entries,
        |a, b| {
            cmp_ledger_credential_parts(
                a.cold_credential_type,
                &a.cold_credential,
                b.cold_credential_type,
                &b.cold_credential,
            )
        },
        |enc, m| {
            enc.array(2).ok();
            enc.u8(m.cold_credential_type).ok();
            enc.bytes(&m.cold_credential).ok();
            if m.hot_status == 0 {
                // CommitteeHotCredential
                enc.array(2).ok();
                enc.u32(0).ok();
                enc.array(2).ok();
                enc.u8(m.hot_credential_type).ok();
                match &m.hot_credential {
                    Some(hot) => enc.bytes(hot).ok(),
                    None => enc.bytes(&[0u8; 28]).ok(),
                };
            } else {
                // CommitteeMemberResigned: [1, StrictMaybe Anchor]
                enc.array(2).ok();
                enc.u32(1).ok();
                encode_resignation_anchor(enc, m);
            }
        },
    );
}

/// A resignation's anchor: `MemberResigned (Maybe Anchor)` in `GetCommitteeMembersState`,
/// `CommitteeMemberResigned (StrictMaybe Anchor)` in `vsCommitteeState`. Both encode as a list
/// of zero or one (`encodeMaybe` / `encodeStrictMaybe`), and `Anchor` as `[url, hash]`
/// (cardano-ledger rev 95b369053fd3: `Api/State/Query/Governance.hs` L57-62,
/// `State/CertState.hs` L321-325).
fn encode_resignation_anchor(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    member: &crate::node::n2c_query::types::CommitteeMemberSnapshot,
) {
    match &member.resigned_anchor {
        Some((url, data_hash)) => {
            enc.array(1).ok();
            enc.array(2).ok();
            enc.str(url).ok();
            enc.bytes(data_hash).ok();
        }
        None => {
            enc.array(0).ok();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_debug_epoch_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    treasury: u64,
    reserves: u64,
    snap_mark: &SnapshotStakeData,
    snap_set: &SnapshotStakeData,
    snap_go: &SnapshotStakeData,
    snap_fee: i128,
    gov: &crate::node::n2c_query::types::GovStateSnapshot,
    retiring: &[(Vec<u8>, u64)],
    dreps: &[crate::node::n2c_query::types::DRepSnapshot],
    committee: &crate::node::n2c_query::types::CommitteeSnapshot,
    gen_delegs: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
    non_myopic: &crate::node::n2c_query::types::NonMyopicSnapshot,
    ledger_detail: &crate::node::n2c_query::types::LedgerStateDetail,
) {
    // EpochState = array(4) [AccountState, LedgerState, SnapShots, NonMyopic]
    enc.array(4).ok();

    // [0] ChainAccountState = array(2) [treasury, reserves]
    enc.array(2).ok();
    enc.u64(treasury).ok();
    enc.u64(reserves).ok();

    // [1] LedgerState — see `encode_ledger_state` (#1027).
    encode_ledger_state(
        enc,
        gov,
        retiring,
        dreps,
        committee,
        gen_delegs,
        ledger_detail,
    );

    // [2] SnapShots
    encode_snapshots(enc, snap_mark, snap_set, snap_go, snap_fee);

    // [3] NonMyopic — real per-pool likelihoods and reward pot (#1067).
    encode_non_myopic(enc, non_myopic);
}

/// One cost-model array, framed per Haskell `variableListLenEncoding`.
///
/// ```haskell
/// lengthThreshold = 23
/// variableListLenEncoding len contents =
///   if len <= lengthThreshold then exactListLenEncoding len contents
///                             else encodeListLenIndef <> contents <> encodeBreak
/// ```
///
/// `EncCBOR CostModel` goes through `encodeFoldableEncoder`, so a real cost
/// model — 166 parameters for PlutusV1, more for V2/V3 — is ALWAYS above the
/// threshold and therefore always indefinite. dugite wrote a definite header at
/// all five sites, so every `costModels` reply differed from cardano-node's
/// bytes: `98 a6` where the Haskell node sends `9f … ff`.
///
/// #938 swept this threshold through the block and transaction encoders and
/// missed the LSQ pparams path. It survived because both framings decode
/// identically — cardano-cli renders the same JSON either way, so no parity
/// suite comparing VALUES could see it. It was found by diffing raw
/// `GetGovState` bytes between a dugite node and cardano-node 11.0.1 on the
/// devnet, at `RatifyState → EnactState → PParams → costModels`.
///
/// Shared rather than inlined five times: the duplication is what let one site
/// drift from the rest in #932/#938, and here all five were wrong together
/// precisely because there was no single place to fix.
fn encode_cost_model(enc: &mut minicbor::Encoder<&mut Vec<u8>>, costs: &[i64]) {
    const LENGTH_THRESHOLD: usize = 23;
    if costs.len() <= LENGTH_THRESHOLD {
        enc.array(costs.len() as u64).ok();
    } else {
        enc.begin_array().ok();
    }
    for cost in costs {
        enc.i64(*cost).ok();
    }
    if costs.len() > LENGTH_THRESHOLD {
        enc.end().ok();
    }
}

/// `encodeMap`/`encodeSet`'s shared `lengthThreshold = 23` rule: definite
/// header at or below it, indefinite (with a matching `close_if_indefinite`)
/// above. Reused here rather than inlined twice (`rs`'s outer Map and each
/// credential's inner Set) — the #938 class of bug is exactly a threshold
/// rule applied at one call site and missed at its sibling.
const VARIABLE_LENGTH_THRESHOLD: usize = 23;

fn open_variable_map(enc: &mut minicbor::Encoder<&mut Vec<u8>>, len: usize) -> bool {
    if len <= VARIABLE_LENGTH_THRESHOLD {
        enc.map(len as u64).ok();
        false
    } else {
        enc.begin_map().ok();
        true
    }
}

fn open_variable_array(enc: &mut minicbor::Encoder<&mut Vec<u8>>, len: usize) -> bool {
    if len <= VARIABLE_LENGTH_THRESHOLD {
        enc.array(len as u64).ok();
        false
    } else {
        enc.begin_array().ok();
        true
    }
}

fn close_if_indefinite(enc: &mut minicbor::Encoder<&mut Vec<u8>>, was_indefinite: bool) {
    if was_indefinite {
        enc.end().ok();
    }
}

/// Write a ledger `Map` the way `encodeMap` does (cardano-ledger-binary rev
/// 95b369053fd3, `Encoding/Encoder.hs` L397-407, L430-444): entries in ascending
/// KEY order, a definite header up to `lengthThreshold = 23` entries and
/// `bf .. ff` above.
///
/// `cmp` must be the Haskell `Ord` of the key type, not the wire order of its
/// encoding: a `Credential` sorts script hashes before key hashes
/// ([`cmp_ledger_credential`]), the opposite of the numeric wire tag. Sorting
/// here, rather than trusting the caller, is deliberate: the snapshots are built
/// from hash maps, and a `Map` is ordered on the wire by definition.
///
/// Every query answered with `LC.toEraCBOR @era` (ouroboros-consensus
/// `Shelley/Ledger/Query.hs` L891-929) goes through the ledger's `EncCBOR`, so
/// this is the right writer for it. The `toCBOR` replies (cardano-binary's
/// `encodeMapSkel`, always definite) are NOT written with it.
fn write_ledger_map<T>(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    entries: &[T],
    cmp: impl Fn(&T, &T) -> std::cmp::Ordering,
    mut write_entry: impl FnMut(&mut minicbor::Encoder<&mut Vec<u8>>, &T),
) {
    let mut sorted: Vec<&T> = entries.iter().collect();
    sorted.sort_by(|a, b| cmp(a, b));
    let indef = open_variable_map(enc, sorted.len());
    for entry in sorted {
        write_entry(enc, entry);
    }
    close_if_indefinite(enc, indef);
}

/// `Ord (KeyHash r)`: the 28 hash bytes, lexicographically.
fn cmp_key_hash(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    a.cmp(b)
}

/// `Ord DRep`, derived: `DRepKeyHash < DRepScriptHash < DRepAlwaysAbstain <
/// DRepAlwaysNoConfidence`, then the hash. The wire `drep_type` is the
/// constructor index, so it is the primary key already.
fn cmp_drep(
    a_type: u8,
    a_hash: Option<&[u8]>,
    b_type: u8,
    b_hash: Option<&[u8]>,
) -> std::cmp::Ordering {
    a_type
        .cmp(&b_type)
        .then_with(|| a_hash.unwrap_or(&[]).cmp(b_hash.unwrap_or(&[])))
}

/// Open a Haskell `Set` the way `encodeSet` writes it at protocol version >= 9
/// (cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs` L479-490):
///
/// ```haskell
/// encodeSet encodeValue f =
///   let foldableEncoding = foldMap' encodeValue f
///       varLenSetEncoding = variableListLenEncoding (Set.size f) foldableEncoding
///    in ifEncodingVersionAtLeast (natVersion @2)
///         ( ifEncodingVersionAtLeast (natVersion @9)
///             (encodeTag setTag <> varLenSetEncoding)
///             varLenSetEncoding )
///         (encodeTag setTag <> exactListLenEncoding (Set.size f) foldableEncoding)
/// ```
///
/// `variableListLenEncoding` (L464-467) writes a definite array up to
/// `lengthThreshold = 23` elements (L442-443) and `9f .. ff` above it. So
/// tag 258 comes first, then the length rule. Every LSQ reply this module
/// encodes is a Conway-era reply (PV >= 9), so the tag is unconditional here.
///
/// The return value goes to [`close_if_indefinite`] after the elements. Before
/// this helper five `Set` sites wrote `tag(258)` + an always-definite
/// `array(n)`, which differs from cardano-node's bytes for any Set of 24 or
/// more elements (e.g. a DRep with 24 delegators). The one ledger `Set` not
/// routed here yet is `spssSelfDelegatedOwners` in [`encode_snap_shot`], which
/// the `StakePoolSnapShot` 11.2.x change rewrites.
///
/// Use this ONLY for a Set reached through `LC.toEraCBOR @era` (ledger
/// `EncCBOR`). A reply that ouroboros-consensus encodes with plain `toCBOR` on
/// a bare `Set` uses cardano-binary's `encodeSetSkel` instead: definite at
/// every size. `GetStakePools` is that exception ([`encode_stake_pools`]).
/// `GetGovState`, `GetConstitution` and `DebugNewEpochState` also say `toCBOR`,
/// but their ledger `ToCBOR` instances are `toEraCBOR @era`, so their Sets are
/// `encodeSet` ones.
fn open_tagged_set(enc: &mut minicbor::Encoder<&mut Vec<u8>>, len: usize) -> bool {
    enc.tag(minicbor::data::Tag::new(258)).ok();
    open_variable_array(enc, len)
}

/// `Reward` — `array(3)[rewardType (0 member, 1 leader), pool, amount]`
/// (`Rewards.hs` `EncCBOR Reward`; `RewardType` is `0 | 1`).
fn encode_reward(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    entry: &crate::node::n2c_query::types::RewardWireEntry,
) {
    enc.array(3).ok();
    enc.u8(if entry.is_member { 0 } else { 1 }).ok();
    enc.bytes(&entry.pool_id).ok();
    enc.i64(entry.amount).ok();
}

/// A `Credential Staking` from the ledger's 32-byte typed hash: byte 28 is the
/// credential type, bytes `0..28` the hash.
fn encode_typed_credential(enc: &mut minicbor::Encoder<&mut Vec<u8>>, cred: &[u8]) {
    debug_assert_eq!(cred.len(), 32, "a credential key must be a typed Hash32");
    enc.array(2).ok();
    enc.u8(cred[28]).ok();
    enc.bytes(&cred[..28]).ok();
}

fn cmp_typed_credential(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    cmp_ledger_credential_parts(a[28], &a[..28], b[28], &b[..28])
}

/// `Map (Credential Staking) (Set Reward)` — `rs` of a `RewardUpdate`, `rewLeaders`
/// and `recentRewardAns`. Neither the `Map` nor the `Set` has a bespoke encoder: both
/// take the library's threshold-23 framing, and the `Set` is tag 258 at PV >= 9.
fn encode_reward_set_map(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    entries: &[(Vec<u8>, Vec<crate::node::n2c_query::types::RewardWireEntry>)],
) {
    // Written in the order given: the callers hold the keys in `Credential`'s ledger order
    // (`sort_reward_wire_credentials`).
    let map_indef = open_variable_map(enc, entries.len());
    for (cred, rewards) in entries {
        encode_typed_credential(enc, cred);
        let set_indef = open_tagged_set(enc, rewards.len());
        for reward in rewards {
            encode_reward(enc, reward);
        }
        close_if_indefinite(enc, set_indef);
    }
    close_if_indefinite(enc, map_indef);
}

/// `NewEpochState[4]` — `StrictMaybe PulsingRewUpdate` (#1071).
///
/// ```haskell
/// data PulsingRewUpdate = Pulsing !RewardSnapShot !Pulser | Complete !RewardUpdate
/// encCBOR (Pulsing s p) = encode (Sum Pulsing 0 !> To s !> To p)
/// encCBOR (Complete r)  = encode (Sum Complete 1 !> To r)
/// ```
///
/// Pinned to real captures in `tests/fixtures/nesru/`:
///
/// ```text
/// SNothing              80                    array(0)
/// SJust (Complete r)    81 82 01 85 ...       array(1)[ array(2)[1, RewardUpdate(5)] ]
/// SJust (Pulsing s p)   81 83 00 88 ...       array(1)[ array(3)[0, RewardSnapShot(8), Pulser(4)] ]
/// ```
///
/// See [`encode_pulsing_reward_update`] for the `Pulsing` arm and
/// [`crate::node::n2c_query::types::PossibleRewardUpdateSnapshot`] for when the node
/// reports `SNothing` instead.
pub(crate) fn encode_possible_reward_update(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    ru: &crate::node::n2c_query::types::PossibleRewardUpdateSnapshot,
) {
    use crate::node::n2c_query::types::PossibleRewardUpdateSnapshot;

    match ru {
        PossibleRewardUpdateSnapshot::SNothing => {
            enc.array(0).ok();
        }
        PossibleRewardUpdateSnapshot::Complete(ru) => {
            // SJust wraps in array(1).
            enc.array(1).ok();
            // The sum: array(2)[tag=1, RewardUpdate].
            enc.array(2).ok();
            enc.u8(1).ok(); // Complete
                            // RewardUpdate = array(5)[deltaT, deltaR, rs, deltaF, nonMyopic].
            enc.array(5).ok();
            enc.u64(ru.delta_treasury).ok(); // deltaT — always >= 0
            enc.i64(clamp_delta_coin_i64(ru.delta_reserves)).ok(); // deltaR — signed
                                                                   // rs :: Map (Credential Staking) (Set Reward). Neither the outer
                                                                   // Map nor the inner Set carries a bespoke encoder — `RewardUpdate`'s
                                                                   // hand-written `EncCBOR` just calls `encCBOR rw` and dispatches to
                                                                   // the library's generic `Map`/`Set` instances, so BOTH get the
                                                                   // standard threshold-23 definite/indefinite framing (#938's exact
                                                                   // rule), and the inner `Set` ALSO gets tag(258) at PV>=9 — oracle-
                                                                   // verified against `encodeMap`/`encodeSet` directly (no analogy).
            encode_reward_set_map(enc, &ru.rs);
            enc.i64(clamp_delta_coin_i64(ru.delta_fee)).ok(); // deltaF — signed
            encode_non_myopic(enc, &ru.non_myopic);
        }
        PossibleRewardUpdateSnapshot::Pulsing(p) => {
            encode_pulsing_reward_update(enc, p);
        }
    }
}

/// `SJust (Pulsing snap pulser)` — `array(1)[array(3)[0, RewardSnapShot, Pulser]]`.
///
/// cardano-ledger rev 95b369053fd3: `RewardUpdate.hs` L177-188 (`RewardSnapShot`, a
/// `Rec` of eight fields), L221-236 (`FreeVars`, four), L330-332 (`Pulser`/`RSLP`, four),
/// L98-99 (`RewardAns`, `array(2)`), L346-348 (`Sum Pulsing 0`); `Shelley/Rewards.hs`
/// L260-269 (`PoolRewardInfo`, five) and `Rewards.hs` `LeaderOnlyReward`.
///
/// Checked against the `Pulsing` capture of a real cardano-node 11.0.1
/// (`tests/fixtures/nesru/pulsing.hex`, whose pool snapshot lacks the BLS field this
/// node writes, see `encode_stake_pool_snap_shot`).
fn encode_pulsing_reward_update(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    p: &crate::node::n2c_query::types::PulsingRewardUpdateSnapshot,
) {
    enc.array(1).ok(); // SJust
    enc.array(3).ok();
    enc.u8(0).ok(); // Pulsing

    // RewardSnapShot
    enc.array(8).ok();
    encode_coin(enc, p.fees);
    enc.array(2).ok();
    enc.u64(p.rew_prot_ver.0).ok();
    enc.u64(p.rew_prot_ver.1).ok();
    encode_non_myopic(enc, &p.rew_non_myopic);
    enc.u64(p.delta_r1).ok();
    enc.u64(p.r).ok();
    enc.u64(p.delta_t1).ok();
    encode_likelihood_map(enc, &p.likelihoods);
    encode_reward_set_map(enc, &p.leaders);

    // Pulser = RSLP pulseSize freeVars balance ans
    enc.array(4).ok();
    enc.u64(p.pulse_size).ok();
    // FreeVars
    enc.array(6).ok();
    encode_credential_set(enc, &p.addrs_rew);
    enc.i64(p.total_stake).ok();
    enc.array(2).ok();
    enc.u64(p.fv_prot_ver.0).ok();
    enc.u64(p.fv_prot_ver.1).ok();
    enc.u64(p.min_pool_cost).ok();
    encode_reduced_rational(enc, p.min_pool_margin.0, p.min_pool_margin.1);
    write_ledger_map(
        enc,
        &p.pool_reward_info,
        |a, b| cmp_key_hash(&a.pool_id, &b.pool_id),
        |enc, info| {
            enc.bytes(&info.pool_id).ok();
            enc.array(5).ok();
            // poolRelativeStake: a `StakeShare` is its `Rational`.
            enc.tag(minicbor::data::Tag::new(30)).ok();
            enc.array(2).ok();
            enc.i64(info.relative_stake.0).ok();
            enc.i64(info.relative_stake.1).ok();
            enc.i64(info.pot).ok();
            encode_stake_pool_snap_shot(enc, &info.pool_ps);
            enc.u64(info.blocks).ok();
            // LeaderOnlyReward = array(2)[pool, amount]
            enc.array(2).ok();
            enc.bytes(&info.pool_id).ok();
            enc.i64(info.leader_amount).ok();
        },
    );
    // balance :: VMap Credential StakeWithDelegation = array(2)[stake, pool]
    write_ledger_map(
        enc,
        &p.balance,
        |a, b| cmp_ledger_credential_parts(a.0, &a.1, b.0, &b.1),
        |enc, (cred_type, hash, stake, pool)| {
            enc.array(2).ok();
            enc.u8(*cred_type).ok();
            enc.bytes(hash).ok();
            enc.array(2).ok();
            enc.u64(*stake).ok();
            enc.bytes(pool).ok();
        },
    );
    // RewardAns = array(2)[accumRewardAns :: Map Credential Reward, recentRewardAns :: RewardEvent]
    enc.array(2).ok();
    write_ledger_map(
        enc,
        &p.accum,
        |a, b| cmp_typed_credential(&a.0, &b.0),
        |enc, (cred, reward)| {
            encode_typed_credential(enc, cred);
            encode_reward(enc, reward);
        },
    );
    encode_reward_set_map(enc, &p.recent);
}

/// `DeltaCoin`/`Integer` fits comfortably in `i64` for any real lovelace
/// quantity (max supply ~4.5e16, `i64::MAX` ~9.2e18) — this only guards
/// against a `i128` value outside that range ever reaching the wire as a
/// silently truncated one, matching this codebase's `encode_int` convention
/// of a loud, explicit narrowing rather than a wrapping cast.
fn clamp_delta_coin_i64(v: i128) -> i64 {
    i64::try_from(v).unwrap_or_else(|_| {
        tracing::warn!(value = v, "DeltaCoin exceeds i64 range, clamping");
        if v > 0 {
            i64::MAX
        } else {
            i64::MIN
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn encode_debug_new_epoch_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    epoch: u64,
    blocks_made_prev: &[(Vec<u8>, u64)],
    blocks_made_cur: &[(Vec<u8>, u64)],
    treasury: u64,
    reserves: u64,
    snap_mark: &SnapshotStakeData,
    snap_set: &SnapshotStakeData,
    snap_go: &SnapshotStakeData,
    snap_fee: i128,
    gov: &crate::node::n2c_query::types::GovStateSnapshot,
    retiring: &[(Vec<u8>, u64)],
    dreps: &[crate::node::n2c_query::types::DRepSnapshot],
    committee: &crate::node::n2c_query::types::CommitteeSnapshot,
    gen_delegs: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
    non_myopic: &crate::node::n2c_query::types::NonMyopicSnapshot,
    possible_reward_update: &crate::node::n2c_query::types::PossibleRewardUpdateSnapshot,
    ledger_detail: &crate::node::n2c_query::types::LedgerStateDetail,
) {
    // NewEpochState (cardano-ledger 12.0.1 `LedgerState/Types.hs` L398-406), array(7) in every
    // era:
    //
    //   [0] nesLastTickSlotNo
    //   [1] EpochNo
    //   [2] BlocksMade (prev epoch) — Map<pool_id_28B, u64>
    //   [3] BlocksMade (cur  epoch) — Map<pool_id_28B, u64>
    //   [4] EpochState — array(4) [AccountState, LedgerState, SnapShots, NonMyopic]
    //   [5] StrictMaybe PulsingRewUpdate (#1071) — array(0) for SNothing;
    //       array(1)[array(2)[1, RewardUpdate(5)]] for SJust (Complete _).
    //       `Pulsing` is `array(1)[array(3)[0, RewardSnapShot, Pulser]]` — see
    //       `encode_pulsing_reward_update`.
    //   [6] StashedAVVMAddresses — CBOR `null` in every post-Shelley era (`()`, `encodeNull`)
    //
    // cardano-node 11.2 has no slot there and a PoolDistr before the last field. 12.0.1 writes
    // this to clients of every version, cardano-cli 11.2 among them, which cannot read it.
    enc.array(7).ok();
    // [0] nesLastTickSlotNo
    enc.u64(ledger_detail.last_tick_slot).ok();

    // [1] EpochNo
    enc.u64(epoch).ok();

    // [2] BlocksMade previous epoch: Map<pool_id(28B), u64>
    encode_pool_id_u64_map(enc, blocks_made_prev);

    // [3] BlocksMade current epoch: Map<pool_id(28B), u64>
    encode_pool_id_u64_map(enc, blocks_made_cur);

    // [4] EpochState = array(4)
    enc.array(4).ok();

    // [4][0] AccountState = array(2) [treasury, reserves]
    enc.array(2).ok();
    enc.u64(treasury).ok();
    enc.u64(reserves).ok();

    // [4][1] LedgerState — see `encode_ledger_state` (#1027).
    encode_ledger_state(
        enc,
        gov,
        retiring,
        dreps,
        committee,
        gen_delegs,
        ledger_detail,
    );

    // [4][2] SnapShots
    encode_snapshots(enc, snap_mark, snap_set, snap_go, snap_fee);

    // [4][3] NonMyopic — real per-pool likelihoods and reward pot (#1067).
    // cncli does not inspect this field, but `cardano-cli query ledger-state`
    // renders both halves and the devnet cli-parity gate compares them.
    encode_non_myopic(enc, non_myopic);

    // [5] StrictMaybe PulsingRewUpdate (#1071).
    encode_possible_reward_update(enc, possible_reward_update);

    // [6] StashedAVVMAddresses = () = CBOR null. See the doc comment above.
    enc.null().ok();
}

/// Encode `DebugChainDepState` (tag 13) as cardano-node 12.0.1's `PraosState`
/// (ouroboros-consensus 12.0.1 `Protocol/PolyPraos.hs` L330-411): `array(8)`, in Dijkstra
/// `array(9)`, with no version around it.
///
///   [0] praosStateLastSlot              — `encodeWithOrigin`: `[]` or `[slot]`
///   [1] praosStateOCertCounters         — Map<KeyHash BlockIssuer, Word64>
///   [2] praosStateEvolvingNonce         — Nonce
///   [3] praosStateCandidateNonce        — Nonce
///   [4] praosStateEpochNonce            — Nonce
///   [5] praosStatePreviousEpochNonce    — Nonce
///   [6] praosStateLabNonce              — Nonce
///   [7] praosStateLastEpochBlockNonce   — Nonce
///   [8] praosStateLeiosAnnouncement     — Dijkstra only
///
/// cardano-node 11.2 writes `[0, state]` with the slot as `[0]` or `[1, slot]`. 12.0.1 does not
/// ask for the version of the client, so cardano-cli 11.2.4 fails on it in `query
/// protocol-state`, `leadership-schedule` and `kes-period-info`, and on this one likewise.
///
/// A `Nonce` is `[0]` (`NeutralNonce`, here an empty or all-zero slice) or `[1, bytes32]`.
#[allow(clippy::too_many_arguments)]
fn encode_debug_chain_dep_state(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    last_slot: u64,
    last_slot_is_origin: bool,
    ocert_counters: &[(Vec<u8>, u64)],
    evolving_nonce: &[u8],
    candidate_nonce: &[u8],
    epoch_nonce: &[u8],
    previous_epoch_nonce: &[u8],
    lab_nonce: &[u8],
    last_epoch_block_nonce: &[u8],
    leios: Option<&Option<EbAnnouncement>>,
) {
    // ouroboros-consensus 12.0.1 `Protocol/PolyPraos.hs` L385-411: no version around it, and
    // Dijkstra's protocol alone has the ninth field.
    // PraosState: array(8) [lastSlot, ocertCounters, evolvingNonce,
    //   candidateNonce, epochNonce, previousEpochNonce, labNonce,
    //   lastEpochBlockNonce]
    enc.array(if leios.is_some() { 9 } else { 8 }).ok();

    // [0] praosStateLastSlot: WithOrigin SlotNo
    // `encodeWithOrigin`: `[]` or `[slot]`.
    enc.array(u64::from(!last_slot_is_origin)).ok();
    if !last_slot_is_origin {
        enc.u64(last_slot).ok();
    }

    // [1] praosStateOCertCounters: Map<KeyHash BlockIssuer, Word64>
    // KeyHash is a 28-byte hash; we use the raw bytes as map key.
    //
    // `toCBOR praosStateOCertCounters` (`Protocol/Praos.hs` L314): cardano-binary's
    // `ToCBOR (Map k v)` is `encodeMapSkel`, DEFINITE at every size, so no
    // 23-entry threshold; keys ascending.
    let mut counters: Vec<&(Vec<u8>, u64)> = ocert_counters.iter().collect();
    counters.sort_by(|a, b| cmp_key_hash(&a.0, &b.0));
    enc.map(counters.len() as u64).ok();
    for (pool_hash, counter) in counters {
        enc.bytes(pool_hash).ok();
        enc.u64(*counter).ok();
    }

    // Helper: encode a Cardano `Nonce` value.
    // NeutralNonce: empty or all-zero bytes → array(1)[0]
    // Nonce(hash):  any non-zero 32-byte slice → array(2)[1, bytes32]
    let encode_nonce = |enc: &mut minicbor::Encoder<&mut Vec<u8>>, nonce: &[u8]| {
        let is_neutral = nonce.is_empty() || nonce.iter().all(|&b| b == 0);
        if is_neutral {
            enc.array(1).ok();
            enc.u8(0).ok();
        } else {
            enc.array(2).ok();
            enc.u8(1).ok();
            enc.bytes(nonce).ok();
        }
    };

    // [2] praosStateEvolvingNonce
    encode_nonce(enc, evolving_nonce);
    // [3] praosStateCandidateNonce
    encode_nonce(enc, candidate_nonce);
    // [4] praosStateEpochNonce
    encode_nonce(enc, epoch_nonce);
    // [5] praosStatePreviousEpochNonce
    encode_nonce(enc, previous_epoch_nonce);
    // [6] praosStateLabNonce
    encode_nonce(enc, lab_nonce);
    // [7] praosStateLastEpochBlockNonce
    encode_nonce(enc, last_epoch_block_nonce);
    // [8] praosStateLeiosAnnouncement: `[0]` if the last header announced nothing, else
    // `[2, [issuer, hash, size]]` (`encodeCertifiable`, L436-441; `encodeLeiosAnnouncement`).
    // The other forms are those of a state on its way into the next epoch or era.
    match leios {
        Some(Some(eb)) => {
            enc.array(2).ok();
            enc.u8(2).ok();
            enc.array(3).ok();
            enc.bytes(eb.issuer.as_ref()).ok();
            enc.bytes(eb.announcement.hash.as_ref()).ok();
            enc.u32(eb.announcement.size).ok();
        }
        Some(None) => {
            enc.array(1).ok();
            enc.u8(0).ok();
        }
        None => {}
    }
}

fn encode_reward_info_pools(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    params: &crate::node::n2c_query::types::RewardParamsSnapshot,
    pools: &[crate::node::n2c_query::types::PoolRewardInfo],
) {
    // `GetRewardInfoPools -> LC.toEraCBOR @era` of `(RewardParams, Map (KeyHash StakePool)
    // RewardInfoPool)` (ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L199-206,
    // L915): a pair is `array(2)`.
    enc.array(2).ok();
    // RewardParams = `Rec RewardParams !> To nOpt !> To a0 !> To rPot !> To totalStake`
    // (cardano-ledger 95b369053fd3 `Shelley/API/Wallet.hs` L406-413): `Word16`, a
    // `NonNegativeInterval` (`tag(30) [n, d]`), two `Coin`s.
    enc.array(4).ok();
    enc.u16(params.n_opt).ok();
    encode_tagged_rational(enc, params.a0.0, params.a0.1);
    enc.u64(params.r_pot).ok();
    enc.u64(params.total_stake).ok();
    // `Map (KeyHash StakePool) RewardInfoPool`, `encodeMap`. A `RewardInfoPool` is the
    // 6-field `Rec` of `Wallet.hs` L424-433: stake, ownerPledge, ownerStake, cost, margin
    // (`UnitInterval`) and `performanceEstimate` as `encodeDouble`, a CBOR float64.
    write_ledger_map(
        enc,
        pools,
        |a, b| cmp_key_hash(&a.pool_id, &b.pool_id),
        |enc, pool| {
            enc.bytes(&pool.pool_id).ok();
            enc.array(6).ok();
            enc.u64(pool.stake).ok();
            enc.u64(pool.owner_pledge).ok();
            enc.u64(pool.owner_stake).ok();
            enc.u64(pool.cost).ok();
            encode_tagged_rational(enc, pool.margin.0, pool.margin.1);
            enc.f64(pool.performance).ok();
        },
    );
}

// ─── Protocol / era history encoding ─────────────────────────────────────────

/// Parse an ISO-8601 UTC timestamp to `(year, dayOfYear, picosecondsOfDay)`.
///
/// Input format: `"2022-04-01T00:00:00Z"` or similar.
pub(crate) fn parse_utctime(s: &str) -> (u64, u64, u64) {
    // Try to parse "YYYY-MM-DDThh:mm:ssZ"
    let s = s.trim_end_matches('Z');
    let parts: Vec<&str> = s.split('T').collect();
    if parts.len() != 2 {
        return (2017, 266, 0); // fallback: mainnet system start
    }
    let date_parts: Vec<u64> = parts[0].split('-').filter_map(|p| p.parse().ok()).collect();
    let time_parts: Vec<u64> = parts[1].split(':').filter_map(|p| p.parse().ok()).collect();

    if date_parts.len() < 3 || time_parts.len() < 3 {
        return (2017, 266, 0);
    }

    let (year, month, day) = (date_parts[0], date_parts[1], date_parts[2]);

    // Calculate day of year
    let days_in_months: [u64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let mut day_of_year = day;
    for (i, &days) in days_in_months.iter().enumerate().take((month - 1) as usize) {
        day_of_year += days;
        if i == 1 && is_leap {
            day_of_year += 1;
        }
    }

    // Picoseconds of day
    let picos = (time_parts[0] * 3600 + time_parts[1] * 60 + time_parts[2]) * 1_000_000_000_000;

    (year, day_of_year, picos)
}

/// Encode `SystemStart` as `UTCTime`: `[year, day_of_year, pico_of_day]`
fn encode_system_start(enc: &mut minicbor::Encoder<&mut Vec<u8>>, time_str: &str) {
    let (year, day_of_year, picos) = parse_utctime(time_str);
    enc.array(3).ok();
    enc.u64(year).ok();
    enc.u64(day_of_year).ok();
    enc.u64(picos).ok();
}

/// Encode Shelley PParams.
///
/// `array(17)` with ProtocolVersion as `array(2) [major, minor]` at [14].
pub(crate) fn encode_shelley_pparams(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pp: &ShelleyPParamsSnapshot,
) {
    enc.array(17).ok();
    enc.u64(pp.min_fee_a).ok(); // [0] txFeePerByte
    enc.u64(pp.min_fee_b).ok(); // [1] txFeeFixed
    enc.u32(pp.max_block_body_size).ok(); // [2] maxBBSize
    enc.u32(pp.max_tx_size).ok(); // [3] maxTxSize
    enc.u16(pp.max_block_header_size).ok(); // [4] maxBHSize
    enc.u64(pp.key_deposit).ok(); // [5] keyDeposit
    enc.u64(pp.pool_deposit).ok(); // [6] poolDeposit
    enc.u32(pp.e_max).ok(); // [7] eMax
    enc.u16(pp.n_opt).ok(); // [8] nOpt
    encode_tagged_rational(enc, pp.a0_num, pp.a0_den); // [9] a0
    encode_tagged_rational(enc, pp.rho_num, pp.rho_den); // [10] rho
    encode_tagged_rational(enc, pp.tau_num, pp.tau_den); // [11] tau
    encode_tagged_rational(enc, pp.d_num, pp.d_den); // [12] d (decentralization)
    encode_nonce(enc, pp.extra_entropy.as_deref()); // [13] extraEntropy

    // [14] protocolVersion
    enc.array(2).ok();
    enc.u64(pp.protocol_version_major).ok();
    enc.u64(pp.protocol_version_minor).ok();
    // [15] minUTxOValue
    enc.u64(pp.min_utxo_value).ok();
    // [16] minPoolCost
    enc.u64(pp.min_pool_cost).ok();
}

/// Encode a picosecond timestamp as a CBOR integer.
///
/// Values that fit in u64 are encoded as a normal CBOR unsigned integer.
/// Larger values (e.g., mainnet Byron end time ~9e19) are encoded as a CBOR
/// positive bignum (tag 2 + big-endian byte string), matching Haskell's
/// Serialise instance for `Fixed E12` (Pico).
fn encode_pico(enc: &mut minicbor::Encoder<&mut Vec<u8>>, value: u128) {
    if value <= u64::MAX as u128 {
        enc.u64(value as u64).ok();
    } else {
        // CBOR tag 2 = positive bignum, followed by big-endian bytes.
        enc.tag(minicbor::data::Tag::new(2)).ok();
        let bytes = value.to_be_bytes();
        // Strip leading zero bytes.
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
        enc.bytes(&bytes[start..]).ok();
    }
}

/// `Serialise Bound` (ouroboros-consensus release-5.4.0.1 `HardFork/History/Summary.hs`
/// L573-581): `array(4) [boundTime, boundSlot, boundEpoch, boundNextPerasRound]`, the last
/// written unconditionally (0 until Peras activates; the decoder accepts the legacy 3 too).
fn encode_bound(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    time_pico: u128,
    slot: u64,
    epoch: u64,
    next_peras_round: u64,
) {
    enc.array(4).ok();
    encode_pico(enc, time_pico);
    enc.u64(slot).ok();
    enc.u64(epoch).ok();
    enc.u64(next_peras_round).ok();
}

fn encode_era_history(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    summaries: &[crate::node::n2c_query::types::EraSummary],
) {
    // Wire format matching Haskell ouroboros-consensus Serialise instances:
    // Indefinite-length array of EraSummary entries.
    // Each EraSummary = array(3) [start_bound, era_end, era_params]
    // Bound = array(4) [relative_time_pico, slot_no, epoch_no, next_peras_round = 0]
    // EraEnd: EraEnd(bound) = encode bound directly; EraUnbounded = null (0xf6)
    // EraParams = array(4) [epoch_size, slot_length_ms, safe_zone, genesis_window]
    // SafeZone: StandardSafeZone(n) = array(3) [0, n, array(1)[0]]
    //           UnsafeIndefiniteSafeZone = array(1) [1]
    //
    // Peras: at the 5.4.0.1 pin `Bound` is ALREADY array(4), its last field written
    // unconditionally (`boundNextPerasRound`, 0 until an era with Peras has run). `EraParams`
    // is array(4), or array(5) for an era with `PerasEnabled`: Dijkstra, round length 90
    // (`Peras/Params.hs` L241-242, `Shelley/Eras.hs` L232). Every earlier era is 4.
    enc.begin_array().ok(); // indefinite-length array (0x9f)
    for (i, summary) in summaries.iter().enumerate() {
        enc.array(3).ok();
        // Start bound: [time_pico, slot, epoch, nextPerasRound]
        encode_bound(
            enc,
            summary.start_time_pico,
            summary.start_slot,
            summary.start_epoch,
            summary.start_next_peras_round,
        );
        // Era end: EraEnd(bound) = Bound directly, EraUnbounded = null
        if let Some(end) = &summary.end {
            encode_bound(
                enc,
                end.time_pico,
                end.slot,
                end.epoch,
                end.next_peras_round,
            );
        } else {
            enc.null().ok();
        }
        // Era params: [epoch_size, slot_length_ms, safe_zone, genesis_window], plus the Peras
        // round length for an era with Peras enabled (`Serialise EraParams`, EraParams.hs
        // L253-266: `NoPerasEnabled -> 4`, `PerasEnabled{} -> 5`).
        enc.array(if summary.peras_round_length.is_some() {
            5
        } else {
            4
        })
        .ok();
        enc.u64(summary.epoch_size).ok();
        enc.u64(summary.slot_length_ms).ok();
        // Safe zone encoding
        let is_last = i == summaries.len() - 1;
        if is_last && summary.end.is_none() {
            // Current/unbounded era: UnsafeIndefiniteSafeZone = array(1) [1]
            enc.array(1).ok();
            enc.u8(1).ok();
        } else {
            // Past era or bounded: StandardSafeZone(n) = array(3) [0, n, [0]]
            enc.array(3).ok();
            enc.u8(0).ok();
            enc.u64(summary.safe_zone).ok();
            enc.array(1).ok();
            enc.u8(0).ok();
        }
        enc.u64(summary.genesis_window).ok();
        if let Some(round_length) = summary.peras_round_length {
            enc.u64(round_length).ok();
        }
    }
    enc.end().ok(); // end indefinite-length array (0xff)
}

fn encode_genesis_config(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    gc: &crate::node::n2c_query::types::GenesisConfigSnapshot,
    with_extra_config: bool,
) {
    // CompactGenesis: the fields of ShelleyGenesis, array(15) up to version 23 of the protocol
    // and array(16) from version 24 on (ouroboros-consensus 12.0.1 `Shelley/Ledger/Query.hs`,
    // `encodeShelleyResult`).
    enc.array(if with_extra_config { 16 } else { 15 }).ok();

    // [0] systemStart: UTCTime = array(3) [year, dayOfYear, picosecondsOfDay]
    let (year, day_of_year, picos) = parse_utctime(&gc.system_start);
    enc.array(3).ok();
    enc.u64(year).ok();
    enc.u64(day_of_year).ok();
    enc.u64(picos).ok();

    // [1] networkMagic: u32
    enc.u32(gc.network_magic).ok();

    // [2] networkId: 0=Testnet, 1=Mainnet
    enc.u8(gc.network_id).ok();

    // [3] activeSlotsCoeff: [num, den] (NO tag(30))
    enc.array(2).ok();
    enc.u64(gc.active_slots_coeff_num).ok();
    enc.u64(gc.active_slots_coeff_den).ok();

    // [4] securityParam: u64
    enc.u64(gc.security_param).ok();

    // [5] epochLength: u64
    enc.u64(gc.epoch_length).ok();

    // [6] slotsPerKESPeriod: u64
    enc.u64(gc.slots_per_kes_period).ok();

    // [7] maxKESEvolutions: u64
    enc.u64(gc.max_kes_evolutions).ok();

    // [8] slotLength: Fixed E6 integer (microseconds)
    enc.u64(gc.slot_length_micros).ok();

    // [9] updateQuorum: u64
    enc.u64(gc.update_quorum).ok();

    // [10] maxLovelaceSupply: u64
    enc.u64(gc.max_lovelace_supply).ok();

    // [11] protocolParams
    encode_shelley_pparams(enc, &gc.protocol_params);

    // [12] genDelegs: Map<hash28 -> array(2)[hash28, hash32]>
    encode_gen_delegs(enc, &gc.gen_delegs);

    // [13] initialFunds: empty map (CompactGenesis)
    enc.map(0).ok();

    // [14] staking: array(2) [empty_map, empty_map] (CompactGenesis)
    enc.array(2).ok();
    enc.map(0).ok();
    enc.map(0).ok();

    // [15] extraConfig: `StrictMaybe`, SNothing in a CompactGenesis
    if with_extra_config {
        enc.array(0).ok();
    }
}

// ─── Ledger peer snapshot encoding ───────────────────────────────────────────

/// `encodeLedgerPeerSnapshot` (ouroboros-network 2.1.1.0 `LedgerPeers/Type.hs` L252-269):
/// `[2, [point, magic, [_ [accumulated share, share, relays]]]]` for the big ledger peers,
/// `[3, [point, magic, [_ [share, relays]]]]` for all (`encodeBigStakePools` L331,
/// `encodeAllStakePools` L358). These are the only two forms of cardano-node 11.2.4.
fn encode_ledger_peer_snapshot(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    point: &dugite_primitives::block::Point,
    network_magic: u32,
    pools: &LedgerPeerSnapshotPools,
) {
    enc.array(2).ok();
    enc.u8(match pools {
        LedgerPeerSnapshotPools::Big(_) => 2,
        LedgerPeerSnapshotPools::All(_) => 3,
    })
    .ok();
    enc.array(3).ok();
    encode_point_raw_block_hash(enc, point);
    enc.u32(network_magic).ok();
    enc.begin_array().ok();
    match pools {
        LedgerPeerSnapshotPools::Big(pools) => {
            for pool in pools {
                enc.array(3).ok();
                encode_untagged_rational(enc, &pool.accumulated);
                encode_untagged_rational(enc, &pool.relative);
                encode_ledger_relays(enc, &pool.relays);
            }
        }
        LedgerPeerSnapshotPools::All(pools) => {
            for (share, relays) in pools {
                enc.array(2).ok();
                encode_untagged_rational(enc, share);
                encode_ledger_relays(enc, relays);
            }
        }
    }
    enc.end().ok();
}

/// `ToCBOR (NonEmpty a)`, an indefinite list.
fn encode_ledger_relays(enc: &mut minicbor::Encoder<&mut Vec<u8>>, relays: &[RelayAccessPoint]) {
    enc.begin_array().ok();
    for relay in relays {
        encode_ledger_relay(enc, relay);
    }
    enc.end().ok();
}

/// `ToCBOR (Ratio Integer)` of cardano-binary: `[numerator, denominator]` in lowest terms,
/// without tag 30. For shares of a stake, which are never negative.
fn encode_untagged_rational(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    r: &num_rational::BigRational,
) {
    enc.array(2).ok();
    for n in [r.numer(), r.denom()] {
        match u64::try_from(n) {
            Ok(n) => {
                enc.u64(n).ok();
            }
            Err(_) => {
                enc.tag(minicbor::data::Tag::new(2)).ok();
                enc.bytes(&n.to_bytes_be().1).ok();
            }
        }
    }
}

/// `encodeLedgerPeerSnapshotPoint` (`LedgerPeers/Type.hs` L309-316):
///   * `GenesisPoint`     → `array(1)[0]`
///   * `BlockPoint s h`   → `array(3)[1, slot, bstr(32)]`
fn encode_point_raw_block_hash(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    point: &dugite_primitives::block::Point,
) {
    use dugite_primitives::block::Point;
    match point {
        Point::Origin => {
            enc.array(1).ok();
            enc.u32(0).ok();
        }
        Point::Specific(slot, hash) => {
            enc.array(3).ok();
            enc.u32(1).ok();
            enc.u64(slot.0).ok();
            enc.bytes(hash.as_ref()).ok();
        }
    }
}

// ─── Hash-size regression tests ───────────────────────────────────────────────
//
// These tests verify that all credential/pool-ID/DRep hashes are encoded as
// exactly 28 bytes in N2C query responses, matching the Cardano wire format.
//
// Background: internally the ledger stores Blake2b-224 (28-byte) hashes as
// Hash32 (zero-padded to 32 bytes) for use as uniform HashMap keys.  When
// building N2C responses these must be truncated back to 28 bytes.  Sending
// 32-byte hashes causes cardano-cli to reject with "hash bytes wrong size".
//
// See GitHub issue #97.
/// Strip the `MsgResult [4, [payload]]` + HFC success wrappers from a full
/// `encode_query_result` output, leaving the inner payload.
///
/// Shared with sibling test modules (`stake.rs` asserts on the encoded σ, which
/// is the only place the #964 denominator is observable).
#[cfg(test)]
pub(crate) fn strip_wrappers_for_test(cbor: &[u8]) -> Vec<u8> {
    let mut dec = minicbor::Decoder::new(cbor);
    dec.array().unwrap();
    dec.u32().unwrap(); // 4 = MsgResult
    dec.array().unwrap(); // HFC EitherMismatch success wrapper
    cbor[dec.position()..].to_vec()
}

#[cfg(test)]
mod tests {

    /// `costModels` arrays must be INDEFINITE, pinned to cardano-node bytes.
    ///
    /// Not derived from the Haskell source but OBSERVED: a live cardano-node
    /// 11.0.1 on the devnet emits `a2 00 9f 1a 00032361 ...` for
    /// `RatifyState -> EnactState -> PParams -> costModels`, where dugite
    /// emitted `a2 00 98 a6 1a 00032361 ...` — `0x9f` (indefinite open)
    /// against `0x98 a6` (definite, 166 entries).
    ///
    /// Both framings decode to the same list, which is why no parity suite
    /// comparing VALUES ever caught it, and why #938's sweep of this exact
    /// threshold could miss the LSQ path with no test going red. Only a raw
    /// byte diff against a running Haskell node shows it.
    #[test]
    fn cost_model_arrays_use_the_indefinite_framing_above_23_entries() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        let costs: Vec<i64> = (0..166).collect();
        super::encode_cost_model(&mut enc, &costs);
        assert_eq!(
            buf[0], 0x9f,
            "166 entries is above lengthThreshold=23, so Haskell emits \
             encodeListLenIndef; got {:#04x}",
            buf[0]
        );
        assert_eq!(
            *buf.last().unwrap(),
            0xff,
            "indefinite arrays close with a break"
        );

        // At or below the threshold the definite form is correct, and emitting
        // the indefinite form there would be just as wrong.
        let mut small = Vec::new();
        let mut e2 = minicbor::Encoder::new(&mut small);
        let short: Vec<i64> = (0..23).collect();
        super::encode_cost_model(&mut e2, &short);
        assert_eq!(
            small[0], 0x97,
            "23 entries stays definite (array(23) = 0x97)"
        );
        assert_ne!(
            *small.last().unwrap(),
            0xff,
            "definite arrays have no break"
        );

        // The boundary itself: 24 must flip.
        let mut b24 = Vec::new();
        let mut e3 = minicbor::Encoder::new(&mut b24);
        let c24: Vec<i64> = (0..24).collect();
        super::encode_cost_model(&mut e3, &c24);
        assert_eq!(b24[0], 0x9f, "24 entries is the first indefinite case");
    }
    use super::*;
    use crate::node::n2c_query::types::{
        CommitteeMemberSnapshot, CommitteeSnapshot, DRepDelegationGroup, DRepKey, DRepSnapshot,
        DRepStakeEntry, PoolDistrEntry, PoolParamsSnapshot, PoolStakeSnapshotEntry,
        StakeAddressSnapshot, StakeDelegDepositEntry, StakePoolSnapshot, StakeSnapshotsResult,
        VoteDelegateeEntry,
    };
    use minicbor::Decoder;

    /// #1027 (P1): `cardano-cli conway query ledger-state` was completely
    /// undecodable — `GetDebugNewEpochState` embedded a bare `array(0)`
    /// where `ConwayGovState` needs `array(7)`, `LedgerState`'s two halves
    /// were in the wrong order, `UTxOState` was `array(5)` instead of the
    /// current `array(6)`, `CertState`'s three sub-records were bare
    /// `array(0)` placeholders, `PoolDistr` was a bare map missing its
    /// `total_active_stake` wrapper and its `IndividualPoolStake` entries
    /// were missing a field, and the top-level `[6]` was `array(0)` instead
    /// of CBOR `null`.
    ///
    /// This test does NOT re-derive its expectations from the encoder under
    /// test — every array length below is copied from the oracle-verified
    /// Haskell source cited in `encode_ledger_state`'s doc comment
    /// (cardano-ledger `a88b60bdcf3248dfe5a2f9372c188c399233f479`), so a
    /// regression that makes the encoder agree with itself but disagree
    /// with Haskell still fails this test. A same-process round-trip is
    /// necessary but not sufficient (see `#[551]`'s standing caveat); the
    /// decisive check is the live `cardano-cli` round-trip recorded in this
    /// issue's PR description, not this test.
    #[test]
    fn issue_1027_debug_new_epoch_state_has_haskell_exact_arities() {
        use crate::node::n2c_query::types::{
            CommitteeMemberSnapshot, GovStateSnapshot, ProtocolParamsSnapshot,
        };

        let gov = GovStateSnapshot {
            cur_pparams: Box::new(ProtocolParamsSnapshot::default()),
            enact_cur_pparams: Box::new(ProtocolParamsSnapshot::default()),
            prev_pparams: Box::new(ProtocolParamsSnapshot::default()),
            constitution_hash: vec![0u8; 32],
            ..GovStateSnapshot::default()
        };
        let committee = CommitteeSnapshot {
            state_only: vec![],
            members: vec![CommitteeMemberSnapshot {
                cold_credential: vec![0xAAu8; 28],
                cold_credential_type: 0,
                hot_status: 0,
                resigned_anchor: None,
                hot_credential: Some(vec![0xBBu8; 28]),
                hot_credential_type: 0,
                member_status: 0,
                expiry_epoch: Some(500),
            }],
            threshold: Some((2, 3)),
            current_epoch: 10,
        };
        let dreps = vec![DRepSnapshot {
            credential_hash: vec![0xCCu8; 28],
            credential_type: 0,
            deposit: 500_000_000,
            anchor_url: None,
            anchor_hash: None,
            expiry_epoch: 20,
            delegators: vec![],
        }];
        let retiring = vec![(vec![0xDDu8; 28], 30u64)];
        let result = QueryResult::DebugNewEpochState {
            ledger_detail: Default::default(),
            epoch: 42,
            blocks_made_prev: vec![],
            blocks_made_cur: vec![],
            treasury: 1_000_000_000,
            reserves: 10_000_000_000,
            snap_mark: Box::new(SnapshotStakeData::default()),
            snap_set: Box::new(SnapshotStakeData::default()),
            snap_go: Box::new(SnapshotStakeData::default()),
            snap_fee: 0,
            gov: Box::new(gov),
            retiring,
            dreps,
            committee: Box::new(committee),
            gen_delegs: vec![(vec![0x11u8; 28], vec![0x22u8; 28], vec![0x33u8; 32])],
            // Two pools, so the map header, the key ordering and the
            // per-Likelihood framing are all exercised — an empty map would
            // assert nothing about the shape this test is named for.
            non_myopic: Box::new(crate::node::n2c_query::types::NonMyopicSnapshot {
                likelihoods: vec![
                    (vec![0x44u8; 28], vec![0.0f32; 100]),
                    (vec![0x55u8; 28], vec![-2.25f32; 100]),
                ],
                reward_pot: 14_031_561_968_424,
            }),
            // This test's focus is the OTHER arities; the `Complete` arm gets
            // its own dedicated test (`complete_reward_update_matches_the_pinned_shape`).
            possible_reward_update: std::sync::Arc::new(
                crate::node::n2c_query::types::PossibleRewardUpdateSnapshot::default(),
            ),
        };

        let encoded = encode_query_result(&result);
        let mut dec = Decoder::new(&encoded);

        // MsgResult: array(2)[4, ...]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u32().unwrap(), 4);
        // HFC EitherMismatch success wrapper: array(1)
        assert_eq!(dec.array().unwrap(), Some(1));

        // NewEpochState = array(7)
        assert_eq!(
            dec.array().unwrap(),
            Some(7),
            "NewEpochState must be array(7)"
        );
        assert_eq!(dec.u64().unwrap(), 0); // [0] nesLastTickSlotNo
        assert_eq!(dec.u64().unwrap(), 42); // [1] EpochNo
        assert_eq!(dec.map().unwrap(), Some(0)); // [2] BlocksMade prev
        assert_eq!(dec.map().unwrap(), Some(0)); // [3] BlocksMade cur

        // [4] EpochState = array(4)
        assert_eq!(dec.array().unwrap(), Some(4), "EpochState must be array(4)");
        assert_eq!(
            dec.array().unwrap(),
            Some(2),
            "ChainAccountState must be array(2)"
        );
        dec.u64().unwrap(); // treasury
        dec.u64().unwrap(); // reserves

        // [4][1] LedgerState = array(3)[CertState, UTxOState, announcement] — CertState FIRST.
        assert_eq!(
            dec.array().unwrap(),
            Some(3),
            "LedgerState must be array(3)"
        );
        assert_eq!(
            dec.array().unwrap(),
            Some(3),
            "CertState must be array(3) and come BEFORE UTxOState"
        );
        // CertState[0] VState = array(3)[vsDReps, vsCommitteeState, vsNumDormantEpochs]
        assert_eq!(dec.array().unwrap(), Some(3), "VState must be array(3)");
        assert_eq!(
            dec.map().unwrap(),
            Some(1),
            "vsDReps must carry the real DRep"
        );
        dec.array().unwrap(); // Credential[2]
        dec.u8().unwrap();
        dec.bytes().unwrap();
        dec.array().unwrap(); // DRepState array(4)
        dec.u64().unwrap();
        dec.array().unwrap(); // StrictMaybe anchor = SNothing
        dec.u64().unwrap();
        dec.tag().unwrap(); // tag 258 delegs set
        dec.array().unwrap();
        assert_eq!(
            dec.map().unwrap(),
            Some(1),
            "vsCommitteeState must be a BARE map (no array wrapper), carrying the real member"
        );
        dec.array().unwrap(); // Credential key
        dec.u8().unwrap();
        dec.bytes().unwrap();
        dec.array().unwrap(); // CommitteeAuthorization = array(2)[0, hotCred]
        dec.u32().unwrap();
        dec.array().unwrap();
        dec.u8().unwrap();
        dec.bytes().unwrap();
        dec.u64().unwrap(); // vsNumDormantEpochs
                            // CertState[1] PState = array(5)
        assert_eq!(dec.array().unwrap(), Some(5), "PState must be array(5)");
        assert_eq!(dec.map().unwrap(), Some(0)); // psVRFKeyHashes
        assert_eq!(dec.map().unwrap(), Some(0)); // psStakePools
        assert_eq!(dec.map().unwrap(), Some(0)); // psFutureStakePoolParams
        assert_eq!(
            dec.map().unwrap(),
            Some(1),
            "psRetiring must carry the real pending retirement"
        );
        dec.bytes().unwrap();
        dec.u64().unwrap();
        assert_eq!(dec.tag().unwrap().as_u64(), 258); // psBlsKeyHashes
        assert_eq!(dec.array().unwrap(), Some(0));
        // CertState[2] DState = array(4)
        assert_eq!(dec.array().unwrap(), Some(4), "DState must be array(4)");
        assert_eq!(dec.map().unwrap(), Some(0)); // dsAccounts
        assert_eq!(dec.map().unwrap(), Some(0)); // dsFutureGenDelegs
                                                 // dsGenDelegs must carry the REAL genesis-delegation map. It was
                                                 // hardcoded `map(0)` until #1027; a real cardano-node answers with the
                                                 // full map (7 entries on preview), so an empty one is a content
                                                 // divergence, not an upstream-matching omission.
        assert_eq!(
            dec.map().unwrap(),
            Some(1),
            "dsGenDelegs must carry the real genesis delegations"
        );
        assert_eq!(dec.bytes().unwrap(), &[0x11u8; 28], "genesis key hash");
        assert_eq!(
            dec.array().unwrap(),
            Some(2),
            "GenDelegPair must be array(2)[delegate_key_hash, vrf_key_hash]"
        );
        assert_eq!(
            dec.bytes().unwrap(),
            &[0x22u8; 28],
            "delegate key hash (28)"
        );
        assert_eq!(dec.bytes().unwrap(), &[0x33u8; 32], "VRF key hash (32)");
        assert_eq!(
            dec.array().unwrap(),
            Some(4),
            "InstantaneousRewards must be array(4)"
        );
        assert_eq!(dec.map().unwrap(), Some(0));
        assert_eq!(dec.map().unwrap(), Some(0));
        dec.i64().unwrap();
        dec.i64().unwrap();

        // LedgerState[1] UTxOState = array(6)
        assert_eq!(
            dec.array().unwrap(),
            Some(6),
            "UTxOState must be array(6), not the old array(5)"
        );
        assert_eq!(dec.map().unwrap(), Some(0)); // utxosUtxo — empty, matches real cardano-node (QFNoTables)
        dec.u64().unwrap(); // utxosDeposited
        dec.u64().unwrap(); // utxosFees
        assert_eq!(
            dec.array().unwrap(),
            Some(7),
            "utxosGovState (ConwayGovState) must be array(7), not a bare array(0) placeholder"
        );
        // Skip the rest of GovState's own internals — `encode_gov_state` has
        // its own dedicated coverage (`golden_future_pparams_...` and the
        // GetGovState tests below); this test only cares that the SHAPE at
        // this exact nesting depth is the real one, not a placeholder. The
        // array(7) header was already consumed above, so all 7 elements
        // remain to be skipped.
        for _ in 0..7 {
            dec.skip().unwrap();
        }
        assert_eq!(dec.map().unwrap(), Some(0)); // utxosInstantStake
        dec.u64().unwrap(); // utxosDonation
        assert_eq!(dec.array().unwrap(), Some(0)); // lsLastEbAnnouncement

        // [4][2] SnapShots = array(4)
        assert_eq!(dec.array().unwrap(), Some(4));
        for _ in 0..4 {
            dec.skip().unwrap();
        }
        // [4][3] NonMyopic = array(2) [likelihoodsNM, rewardPotNM]
        //
        // Was two bare `skip()`s while both halves were hardcoded — which is
        // precisely why the hardcoding survived this test (#1067).
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.map().unwrap(),
            Some(2),
            "likelihoodsNM must be a DEFINITE map (2 <= 23, encodeMap threshold)"
        );
        for expected_key in [0x44u8, 0x55u8] {
            assert_eq!(
                dec.bytes().unwrap(),
                &[expected_key; 28],
                "likelihoodsNM keys must be bstr(28) in ascending order"
            );
            assert_eq!(
                dec.array().unwrap(),
                None,
                "a Likelihood must be an INDEFINITE array — 100 > 23, so \
                 variableListLenEncoding applies (#938)"
            );
            let mut n = 0;
            while dec.datatype().unwrap() != minicbor::data::Type::Break {
                dec.f32().unwrap();
                n += 1;
            }
            dec.skip().unwrap(); // the break byte
            assert_eq!(n, 100, "a Likelihood carries exactly 100 LogWeights");
        }
        assert_eq!(
            dec.u64().unwrap(),
            14_031_561_968_424,
            "rewardPotNM must be the real pot, not the hardcoded 0"
        );

        // [5] StrictMaybe RewardUpdate = array(0)
        assert_eq!(dec.array().unwrap(), Some(0));

        // [6] StashedAVVMAddresses — CBOR null, not array(0).
        assert!(
            dec.datatype().unwrap() == minicbor::data::Type::Null,
            "StashedAVVMAddresses must be CBOR null (0xf6), not array(0)"
        );
        dec.null().unwrap();
    }

    /// #1071: `NewEpochState[4]` — `SNothing` case, must stay `array(0)`.
    ///
    /// This is what dugite emitted for EVERY case before #1071; the point of
    /// this test is that it still emits exactly this for the case that is
    /// genuinely `SNothing` (no pulser this epoch), now that `Complete` is a
    /// real encoder rather than a hardcoded fallback.
    #[test]
    fn possible_reward_update_snothing_is_array0() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        super::encode_possible_reward_update(
            &mut enc,
            &crate::node::n2c_query::types::PossibleRewardUpdateSnapshot::SNothing,
        );
        assert_eq!(buf, vec![0x80], "SNothing must be the bare array(0) byte");
    }

    /// #1071: `NewEpochState[4]` — `SJust (Complete r)`, pinned against the
    /// OUTER structural bytes of the real cardano-node 11.0.1 capture at
    /// `tests/fixtures/nesru/complete-nonzero.hex` (documented in
    /// `nesru_wire_shape.rs`, which pins the same four leading bytes off the
    /// raw fixture): `81 82 01 85` = `array(1)[array(2)[1, array(5)[...]]]`.
    ///
    /// This does not (and cannot, without fabricating a credential/pool/
    /// amount triple matching the real capture) assert byte-identity with
    /// the fixture beyond that outer frame — see
    /// `PossibleRewardUpdateSnapshot`'s doc for what is and is not modeled.
    /// The `rs` KEY shape itself (`array(2)[disc, hash28]`, not a bare
    /// `bstr(32)`) is what
    /// `complete_reward_update_rs_keys_match_a_real_cardano_node_11_0_1_capture`
    /// below RED-proves against the real capture; this test additionally
    /// covers a SCRIPT credential (disc=1), which the fixture happens not to
    /// contain any of.
    /// A `Reward`'s amount is a `Coin` (an `Integer`). A leader reward is
    /// negative when reserves exceed the max supply, and must go on the wire
    /// as a CBOR negative integer (major type 1), while every non-negative
    /// amount stays major type 0 exactly as before.
    #[test]
    fn reward_amount_is_a_signed_coin_on_the_wire() {
        use crate::node::n2c_query::types::{
            CompletedRewardUpdateSnapshot, NonMyopicSnapshot, PossibleRewardUpdateSnapshot,
            RewardWireEntry,
        };
        let mut key = vec![0u8; 32];
        key[..28].copy_from_slice(&[0x10u8; 28]);
        let ru = PossibleRewardUpdateSnapshot::Complete(Box::new(CompletedRewardUpdateSnapshot {
            delta_treasury: 0,
            delta_reserves: 0,
            delta_fee: 0,
            rs: vec![(
                key,
                vec![
                    RewardWireEntry {
                        is_member: false,
                        pool_id: vec![0x40u8; 28],
                        amount: -83_076_923_078_770,
                    },
                    RewardWireEntry {
                        is_member: true,
                        pool_id: vec![0x41u8; 28],
                        amount: 12_345,
                    },
                ],
            )],
            non_myopic: NonMyopicSnapshot {
                likelihoods: vec![],
                reward_pot: 0,
            },
        }));
        let mut buf = Vec::new();
        super::encode_possible_reward_update(&mut minicbor::Encoder::new(&mut buf), &ru);

        // -83_076_923_078_770 = -(n + 1) with n = 83_076_923_078_769
        let mut neg = vec![0x3bu8];
        neg.extend_from_slice(&83_076_923_078_769u64.to_be_bytes());
        assert!(
            buf.windows(neg.len()).any(|w| w == neg.as_slice()),
            "a negative Coin must encode as CBOR major type 1: {buf:02x?}"
        );
        // 12_345 stays the unsigned 0x19 0x30 0x39.
        assert!(buf.windows(3).any(|w| w == [0x19, 0x30, 0x39]));
    }

    /// `EncCBOR RewardUpdate` (cardano-ledger rev 95b369053f,
    /// `Shelley/RewardUpdate.hs` L125-132) writes `encCBOR dt`,
    /// `encCBOR (invert dr)`, `encCBOR rw`, `encCBOR (invert df)`, `encCBOR nm`.
    /// `completeRupd` (`LedgerState/PulsingReward.hs` L273-276) builds the
    /// in-memory `deltaR = invert (toDeltaCoin deltaR1) <> toDeltaCoin deltaR2`
    /// and `deltaF = invert (toDeltaCoin feesSS)`. So on the wire deltaR is
    /// `deltaR1 - deltaR2` and deltaF is `+feesSS`. The expected bytes are
    /// derived here from the Haskell rule, independently of the node's
    /// own construction.
    #[test]
    fn complete_reward_update_deltas_follow_the_haskell_invert_rule() {
        use crate::node::n2c_query::types::{
            CompletedRewardUpdateSnapshot, NonMyopicSnapshot, PossibleRewardUpdateSnapshot,
        };
        let delta_t1: i128 = 3_597_944_403_489;
        let delta_r1: i128 = 17_989_722_017_445;
        let delta_r2: i128 = 4_321;
        let fees_ss: u64 = 28_399_205_434;

        // Haskell's in-memory values (`completeRupd`) ...
        let hs_delta_r = -delta_r1 + delta_r2;
        let hs_delta_f = -i128::from(fees_ss);
        // ... and what `EncCBOR` puts on the wire (`invert`).
        let wire_dr = i64::try_from(-hs_delta_r).unwrap();
        let wire_df = i64::try_from(-hs_delta_f).unwrap();
        assert!(wire_dr > 0 && wire_df > 0);

        let ru = PossibleRewardUpdateSnapshot::Complete(Box::new(CompletedRewardUpdateSnapshot {
            delta_treasury: delta_t1 as u64,
            // dugite's `compute_reward_update` convention: positive debits.
            delta_reserves: delta_r1 - delta_r2,
            delta_fee: CompletedRewardUpdateSnapshot::wire_delta_fee(fees_ss.into()),
            rs: vec![],
            non_myopic: NonMyopicSnapshot::default(),
        }));
        let mut got = Vec::new();
        super::encode_possible_reward_update(&mut minicbor::Encoder::new(&mut got), &ru);

        let mut want = Vec::new();
        {
            let mut e = minicbor::Encoder::new(&mut want);
            e.array(1).unwrap(); // SJust
            e.array(2).unwrap();
            e.u8(1).unwrap(); // Complete
            e.array(5).unwrap();
            e.u64(delta_t1 as u64).unwrap();
            e.i64(wire_dr).unwrap();
            e.map(0).unwrap(); // rs
            e.i64(wire_df).unwrap();
            super::encode_non_myopic(&mut e, &NonMyopicSnapshot::default());
        }
        assert_eq!(
            got, want,
            "deltaR/deltaF must be the inverted Haskell values"
        );
    }

    #[test]
    fn complete_reward_update_matches_the_pinned_outer_shape() {
        use crate::node::n2c_query::types::{
            CompletedRewardUpdateSnapshot, NonMyopicSnapshot, PossibleRewardUpdateSnapshot,
            RewardWireEntry,
        };

        // Typed Hash32 credential keys (32 bytes total): bytes 0..28 are the
        // raw hash, byte 28 is the discriminator (0 = KeyHashObj,
        // 1 = ScriptHashObj), bytes 29..32 stay zero padding — see
        // `Credential::to_typed_hash32`.
        let mut key_hash = vec![0u8; 32];
        key_hash[..28].copy_from_slice(&[0x10u8; 28]);
        key_hash[28] = 0x00; // KeyHashObj
        let mut key_script = vec![0u8; 32];
        key_script[..28].copy_from_slice(&[0x20u8; 28]);
        key_script[28] = 0x01; // ScriptHashObj

        let ru = PossibleRewardUpdateSnapshot::Complete(Box::new(CompletedRewardUpdateSnapshot {
            delta_treasury: 3_597_944_403_489,
            delta_reserves: 17_989_722_017_445,
            delta_fee: 555_555,
            rs: vec![
                (
                    key_hash.clone(),
                    vec![RewardWireEntry {
                        is_member: true,
                        pool_id: vec![0x40u8; 28],
                        amount: 12_345,
                    }],
                ),
                (
                    key_script.clone(),
                    vec![
                        RewardWireEntry {
                            is_member: false,
                            pool_id: vec![0x41u8; 28],
                            amount: 54_321,
                        },
                        RewardWireEntry {
                            is_member: true,
                            pool_id: vec![0x42u8; 28],
                            amount: 999,
                        },
                    ],
                ),
            ],
            non_myopic: NonMyopicSnapshot {
                likelihoods: vec![(vec![0x44u8; 28], vec![0.0f32; 100])],
                reward_pot: 14_031_561_968_424,
            },
        }));

        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        super::encode_possible_reward_update(&mut enc, &ru);

        assert_eq!(buf[0], 0x81, "SJust must wrap in array(1)");
        assert_eq!(buf[1], 0x82, "the sum must be array(2)");
        assert_eq!(buf[2], 0x01, "sum tag 1 = Complete");
        assert_eq!(buf[3], 0x85, "RewardUpdate must be array(5)");

        // Decode it back and check the fields land where the shape says,
        // including that the multi-entry credential's Set is tag-258
        // wrapped and its entries are ordered leader-before-member.
        let mut dec = minicbor::Decoder::new(&buf);
        dec.array().unwrap(); // SJust
        dec.array().unwrap(); // sum
        dec.u8().unwrap(); // tag
        dec.array().unwrap(); // RewardUpdate
        assert_eq!(dec.u64().unwrap(), 3_597_944_403_489, "deltaT");
        assert_eq!(dec.i64().unwrap(), 17_989_722_017_445, "deltaR");
        assert_eq!(dec.map().unwrap(), Some(2), "rs must be map(2)");
        assert_eq!(
            dec.array().unwrap(),
            Some(2),
            "a Credential key is array(2)[disc, hash28], not a bare bstr"
        );
        assert_eq!(dec.u8().unwrap(), 0, "KeyHashObj discriminator");
        assert_eq!(dec.bytes().unwrap(), &[0x10u8; 28]);
        assert_eq!(
            dec.tag().unwrap(),
            minicbor::data::Tag::new(258),
            "rs's value is a Set — tag 258 at PV>=9"
        );
        assert_eq!(dec.array().unwrap(), Some(1));
        dec.array().unwrap(); // Reward
        assert_eq!(dec.u8().unwrap(), 0, "MemberReward = 0");
        dec.bytes().unwrap();
        dec.u64().unwrap();
        assert_eq!(dec.array().unwrap(), Some(2), "second Credential key");
        assert_eq!(dec.u8().unwrap(), 1, "ScriptHashObj discriminator");
        assert_eq!(dec.bytes().unwrap(), &[0x20u8; 28]);
        dec.tag().unwrap();
        assert_eq!(dec.array().unwrap(), Some(2));
        dec.array().unwrap(); // Reward[0] — leader-first
        assert_eq!(
            dec.u8().unwrap(),
            1,
            "LeaderReward = 1, and must sort BEFORE the member entry"
        );
        dec.bytes().unwrap();
        dec.u64().unwrap();
        dec.array().unwrap(); // Reward[1]
        assert_eq!(dec.u8().unwrap(), 0, "MemberReward = 0, sorts second");
        dec.bytes().unwrap();
        dec.u64().unwrap();
        assert_eq!(dec.i64().unwrap(), 555_555, "deltaF");
        // nonMyopic — shared encoder, already covered elsewhere; just check
        // the shape lands.
        assert_eq!(dec.array().unwrap(), Some(2));
    }

    /// #1071 follow-up (P1) — `rs`'s outer map KEY shape, RED-proven against
    /// a REAL cardano-node 11.0.1 capture, not merely internal
    /// self-consistency (which is exactly the trap that let the bare-`bstr`
    /// shape ship in the first place: the old test above encoded and decoded
    /// its own invented shape and could never have caught the mismatch).
    ///
    /// The fixture's `rs` map holds 21 real credentials (all `KeyHashObj`
    /// here — the devnet that produced this capture seeded no script
    /// credentials), including credential #12, a LEADER reward of amount
    /// **0** — the same real data that grounds the zero-amount-leader fix
    /// (`build_pool_reward_table`, `rewards.rs`), reproduced here for free
    /// since this test round-trips the WHOLE `rs` map rather than one entry.
    #[test]
    fn complete_reward_update_rs_keys_match_a_real_cardano_node_11_0_1_capture() {
        use crate::node::n2c_query::types::{
            CompletedRewardUpdateSnapshot, NonMyopicSnapshot, PossibleRewardUpdateSnapshot,
            RewardWireEntry,
        };

        // Hand-transcribed from `tests/fixtures/nesru/complete-nonzero.hex`
        // by decoding it with a generic CBOR item-length walker (not by eye)
        // — (disc, hash28_hex, &[(reward_type, pool28_hex, amount)]), in the
        // EXACT order the fixture's own map holds them (ascending hash —
        // Haskell's `Ord Credential`, all entries here sharing disc=0 so the
        // Script-vs-Key ordering direction is NOT exercised by this test;
        // see `sort_reward_wire_credentials_sorts_script_before_keyhash` in
        // `query.rs` for that, oracle-grounded since no real capture
        // contains a script staking credential).
        type RewardEntryFixture = (u8, &'static str, u64);
        type CredentialFixture = (u8, &'static str, &'static [RewardEntryFixture]);
        const RS_ENTRIES: &[CredentialFixture] = &[
            (
                0,
                "1bd4abdab3e7761cf7a9dc62334c76dee4dbb6406e2d642d02bebec0",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "2329331736ed8072ac0ba808389dfdfa0b14df16d83109170a7dd31a",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "23c37d4a5a3f7f7a51a0fb8344ebfec99f0083c4023307e0c8c97050",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "28e7b84c6ee1d0ff0f640eade0a83351d08456c615172b968ddbd7a3",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "2e3819ad0db710a8950d312accd54ebdcdf67c0f426dcc944438377e",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "35be02851eeab868faa3612ff59b297daddd4d904c6f99d120ecb47e",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "3de7ca4ac6418bda87a465e6455916e901c5e987d81fa7873e28de3f",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "4399c566560d6bccc469add6f0a651a636102595bb8cbd02deefe494",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "459258e5ddd2db9074804cc417157aa28b5550109c62a3e6f641b0ac",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "501752b2f756639c4045d3427d1874d5b3283e7f108c35dbc6a4d4a7",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "55c68cc7487c924df7e4bb53fec3d694c87bffdec685ac0ee7f982a3",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "73a48e3e6ffea6f855e1ce720b14d9b2a730e28e5348a136bd2729a9",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "821ec5be362cb7d069d6aafd893b4ce1dbc5ad9e8157e5a24295e581",
                &[(
                    1,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    0,
                )],
            ),
            (
                0,
                "9eda0b97e963347b9033c72d2aba101446b0cb24f48a4d9dba429559",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "b2606ae71bd8e0812776c5d8308c499ba763f24713367647afd1b756",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "b7427ccc509baefa59bfd2a57eb13d95b1c048f301f0c1c7d48992c4",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "c5d2326dec2fda340f6057aaa10bb0f878d18cfe3d903a793859b338",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "c7f8087f81c57ed6cab24e65e5c49e46a0db8bcb270a018051811bd4",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "c93831142b5a41a0963194a5f2582f4556db572ea75438dd5e6a77cc",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "e97280ed5ae19ab3506c5ad74082324e23285dbfd2c682d98aad0933",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
            (
                0,
                "f7109a9da8c2c2f62b45d45a72ea153280db9ed7a75cac7b8312c76a",
                &[(
                    0,
                    "dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd",
                    1107059816,
                )],
            ),
        ];

        let rs: Vec<(Vec<u8>, Vec<RewardWireEntry>)> = RS_ENTRIES
            .iter()
            .map(|(disc, hash_hex, entries)| {
                let hash = hex::decode(hash_hex).unwrap();
                let mut key = vec![0u8; 32];
                key[..28].copy_from_slice(&hash);
                key[28] = *disc;
                let wire_entries = entries
                    .iter()
                    .map(|(rtype, pool_hex, amount)| RewardWireEntry {
                        is_member: *rtype == 0,
                        pool_id: hex::decode(pool_hex).unwrap(),
                        amount: i64::try_from(*amount).expect("fixture amount fits i64"),
                    })
                    .collect();
                (key, wire_entries)
            })
            .collect();

        // deltaT/deltaR straight off the capture (`tests/fixtures/nesru/complete-nonzero.hex`).
        let ru = PossibleRewardUpdateSnapshot::Complete(Box::new(CompletedRewardUpdateSnapshot {
            delta_treasury: 3_597_944_403_489,
            delta_reserves: 3_620_085_599_809,
            delta_fee: 0,
            rs,
            non_myopic: NonMyopicSnapshot::default(),
        }));

        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        super::encode_possible_reward_update(&mut enc, &ru);

        let fixture_hex = include_str!("../../../../../tests/fixtures/nesru/complete-nonzero.hex");
        let fixture = hex::decode(fixture_hex.trim()).expect("fixture hex");

        // `rs` occupies fixture[22..1552] — the 4-byte outer header
        // (`81 82 01 85`) plus two 9-byte 64-bit uints (deltaT, deltaR) put
        // `rs`'s `0xb5` (map(21)) header at offset 22; walking the map's own
        // definite-length framing to its end lands at 1552. Verified by
        // decoding the fixture with a generic CBOR item-length walker, not
        // asserted from this encoder's own output.
        const RS_START: usize = 22;
        const RS_END: usize = 1552;
        // NOTE: `buf.len() != fixture.len()` in general — `non_myopic` here
        // is `NonMyopicSnapshot::default()` (empty), while the capture's real
        // `nonMyopic` carries two pools' 100-entry likelihood arrays. Only
        // the `rs` SLICE is compared; the leading 22 bytes (the fixed-width
        // outer header, deltaT, deltaR) are identical by construction since
        // those values were transcribed from the same capture.
        assert_eq!(
            &buf[..RS_START],
            &fixture[..RS_START],
            "the header before rs (SJust/sum/tag/array5/deltaT/deltaR) must \
             match — this is a precondition for RS_START/RS_END being valid \
             offsets into `buf`, not just into `fixture`"
        );
        assert_eq!(
            &buf[RS_START..RS_END],
            &fixture[RS_START..RS_END],
            "rs must reproduce the real capture byte-for-byte: definite \
             map(21) framing, each key as array(2)[disc, hash28], the \
             zero-amount leader entry at credential #12, tag-258 Sets"
        );

        // RED proof: apply the OLD (pre-fix) shape — a bare `bstr(32)`
        // credential key instead of `array(2)[disc, hash28]` — to the
        // IDENTICAL sorted data, and confirm it does NOT reproduce the real
        // capture. If it did, this fixture would be incapable of
        // discriminating the old shape from the new one and the assertion
        // above would prove nothing.
        let mut old_buf = Vec::new();
        {
            let mut enc = minicbor::Encoder::new(&mut old_buf);
            enc.map(RS_ENTRIES.len() as u64).ok();
            for (disc, hash_hex, entries) in RS_ENTRIES {
                let hash = hex::decode(hash_hex).unwrap();
                let mut key = vec![0u8; 32];
                key[..28].copy_from_slice(&hash);
                key[28] = *disc;
                enc.bytes(&key).ok(); // the pre-fix shape: bare bstr(32)
                enc.tag(minicbor::data::Tag::new(258)).ok();
                enc.array(entries.len() as u64).ok();
                for (rtype, pool_hex, amount) in *entries {
                    enc.array(3).ok();
                    enc.u8(*rtype).ok();
                    enc.bytes(&hex::decode(pool_hex).unwrap()).ok();
                    enc.u64(*amount).ok();
                }
            }
        }
        assert_ne!(
            old_buf,
            &fixture[RS_START..RS_END],
            "the pre-fix bstr(32)-key shape must NOT reproduce a real \
             capture — if it did, this fixture could not have caught the \
             P1 defect, and #1071's original test ('complete_reward_update_\
             matches_the_pinned_outer_shape') would never have gone red on \
             the wrong shape it was pinning"
        );
    }

    /// #1071/#938: `rs`'s OUTER map gets the same threshold-23
    /// definite/indefinite framing as `costModels` and every other
    /// `encodeMap`-backed field — `RewardUpdate`'s hand-written `EncCBOR`
    /// dispatches `rs` straight through the library's generic `Map`
    /// instance with no bypass (oracle-verified against
    /// `Cardano.Ledger.Shelley.RewardUpdate`, not inferred by analogy). A
    /// real network's `rs` routinely holds far more than 23 credentials —
    /// this is the realistic case, not the corner one.
    #[test]
    fn complete_reward_update_rs_map_goes_indefinite_above_23_credentials() {
        use crate::node::n2c_query::types::{
            CompletedRewardUpdateSnapshot, NonMyopicSnapshot, PossibleRewardUpdateSnapshot,
            RewardWireEntry,
        };

        let make = |n: usize| {
            PossibleRewardUpdateSnapshot::Complete(Box::new(CompletedRewardUpdateSnapshot {
                delta_treasury: 0,
                delta_reserves: 0,
                delta_fee: 0,
                rs: (0..n)
                    .map(|i| {
                        (
                            vec![i as u8; 32],
                            vec![RewardWireEntry {
                                is_member: true,
                                pool_id: vec![0u8; 28],
                                amount: 1,
                            }],
                        )
                    })
                    .collect(),
                non_myopic: NonMyopicSnapshot::default(),
            }))
        };

        let encode = |n: usize| {
            let ru = make(n);
            let mut buf = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut buf);
            super::encode_possible_reward_update(&mut enc, &ru);
            buf
        };

        let at_23 = encode(23);
        let at_24 = encode(24);

        // Walk to the `rs` map header: array(1) SJust, array(2) sum, tag(1),
        // array(5) RewardUpdate, deltaT(0x00), deltaR(0x00), then `rs`.
        assert_eq!(&at_23[0..6], &[0x81, 0x82, 0x01, 0x85, 0x00, 0x00]);
        assert_eq!(
            at_23[6], 0xb7,
            "23 credentials: definite map header (0xa0 | 23 = 0xb7)"
        );
        assert_eq!(&at_24[0..6], &[0x81, 0x82, 0x01, 0x85, 0x00, 0x00]);
        assert_eq!(
            at_24[6], 0xbf,
            "24 credentials: indefinite map header (0xbf), not a wider definite one"
        );
        // The indefinite form must close with a break (0xff) right after the
        // 24th credential's single-entry Set, before `deltaF`.
        assert!(
            at_24.windows(2).any(|w| w == [0xff, 0x00]),
            "indefinite rs map must close with 0xff before deltaF"
        );
    }

    /// #1027 root cause: `PoolDistr.pdTotalActiveStake` is a `NonZero Coin`
    /// upstream, so a literal `0` makes the WHOLE `NewEpochState` reply
    /// undecodable — which is exactly what `cardano-cli query ledger-state`
    /// hit on any chain with no active stake (origin, or any pre-delegation
    /// epoch). A real cardano-node at the same point emits `1`.
    ///
    /// This is deliberately asserted on the ENCODED BYTES rather than on the
    /// snapshot value: the `.max(1)` clamp already existed for the ratio
    /// denominator and simply never reached the encoded field, so a test that
    /// only checked the clamp's input would have passed against the bug.
    /// BYTE FIXTURE captured from cardano-node 11.0.1's OWN N2C socket.
    ///
    /// `NonMyopic` was `array(2) [map(0), 0]` in dugite until #1067 — both
    /// halves hardcoded. Neither could be inferred safely from the Haskell
    /// types, so the shape below is empirical: run
    /// `cargo run -p dugite-network --example capture_non_myopic -- <sock> <magic>`
    /// against a node whose `likelihoodsNM` is NON-EMPTY, which on a fresh
    /// devnet means epoch 3 or later (slot ~1200 at `epochLength = 400`).
    /// Capturing earlier returns `a0` and would have "confirmed" the hardcoded
    /// empty map by accident.
    ///
    /// Three things this pins that reading `deriving EncCBOR` would get wrong:
    ///
    /// ```text
    ///   82                      NonMyopic = array(2)
    ///   a2                      likelihoodsNM = DEFINITE map(2)   <- 2 <= 23
    ///   581c <28 bytes>         pool id
    ///   9f  fa........ x100  ff Likelihood = INDEFINITE array     <- 100 > 23
    ///   1b <8 bytes>            rewardPotNM
    /// ```
    ///
    /// * the map is DEFINITE because `encodeMap` switches at 23 entries;
    /// * each `Likelihood` is INDEFINITE because `variableListLenEncoding`
    ///   switches at the same threshold and a `Likelihood` always has 100
    ///   elements — a definite `0x98 0x64` header is the natural-looking wrong
    ///   answer here (#938);
    /// * every `LogWeight` is `0xfa` float32, never `0xf9` half or `0xfb`
    ///   double, at every magnitude — `EncCBOR Float = encodeFloat` is a
    ///   distinct primitive from `encodeFloat16` with no shortest-form logic.
    ///
    /// POOL_B is a real zero-stake pool: `sigma = 0` makes `t = 0`, so every
    /// log-weight is exactly `0.0`. cardano-cli renders it as 100 x `1` because
    /// its JSON view shows `exp(LogWeight)` — do NOT validate against that JSON,
    /// which reports `1.4e305` and `+inf` for a field that is an f32.
    ///
    /// THIS TEST EXISTS TO FAIL LOUDLY ON A NODE BUMP. If a future cardano-node
    /// changes this shape, RE-CAPTURE with the example above and update these
    /// bytes deliberately — never adjust the encoder until the test passes
    /// again. Silent re-fitting is how a wire encoder ends up matching nothing.
    #[test]
    fn non_myopic_bytes_match_a_cardano_node_11_0_1_capture() {
        use crate::node::n2c_query::types::NonMyopicSnapshot;

        const POOL_A: &str = "55cf8ff54601445d6cfde29af421492606909808d27f7fa2907b7b39";
        const POOL_B: &str = "af8ada6478a95a98d2e4329b93d1d3905bfd4eab9a28834c51e83365";

        /// cardano-node's own 100 LogWeights for POOL_A, as decimal f32
    /// literals. Written independently of the expected hex below so a
    /// byte-order or float-width bug still fails the comparison.
    #[rustfmt::skip]
    const POOL_A_WEIGHTS: [f32; 100] = [
        0.0f32, 212.52563f32, 311.01892f32, 375.68585f32, 423.83038f32,
        462.1482f32, 493.94257f32, 521.0882f32, 544.7521f32, 565.71014f32,
        584.5048f32, 601.5299f32, 617.0807f32, 631.3839f32, 644.6178f32,
        656.92487f32, 668.42084f32, 679.2009f32, 689.3446f32, 698.9186f32,
        707.97974f32, 716.5767f32, 724.7516f32, 732.5408f32, 739.9763f32,
        747.08636f32, 753.89575f32, 760.42664f32, 766.6987f32, 772.72974f32,
        778.5355f32, 784.13055f32, 789.52783f32, 794.7392f32, 799.77545f32,
        804.6464f32, 809.3612f32, 813.9281f32, 818.3548f32, 822.6483f32,
        826.8152f32, 830.86145f32, 834.7928f32, 838.6144f32, 842.33105f32,
        845.9474f32, 849.4677f32, 852.8959f32, 856.2357f32, 859.4906f32,
        862.6639f32, 865.75867f32, 868.77783f32, 871.7241f32, 874.60016f32,
        877.4083f32, 880.151f32, 882.8304f32, 885.4485f32, 888.0073f32,
        890.5088f32, 892.95465f32, 895.34656f32, 897.68616f32, 899.975f32,
        902.2145f32, 904.406f32, 906.55096f32, 908.6506f32, 910.7061f32,
        912.7186f32, 914.6894f32, 916.6193f32, 918.50946f32, 920.3609f32,
        922.17444f32, 923.95105f32, 925.6915f32, 927.3968f32, 929.06757f32,
        930.70465f32, 932.3088f32, 933.8806f32, 935.4209f32, 936.9303f32,
        938.40936f32, 939.85876f32, 941.27905f32, 942.6708f32, 944.03455f32,
        945.37085f32, 946.6802f32, 947.963f32, 949.2199f32, 950.45123f32,
        951.6574f32, 952.839f32, 953.9962f32, 955.12964f32, 956.23956f32,
    ];

        const REWARD_POT: u64 = 13959940472045;

        let nm = NonMyopicSnapshot {
            likelihoods: vec![
                (hex::decode(POOL_A).unwrap(), POOL_A_WEIGHTS.to_vec()),
                // A zero-stake pool: t = 0 makes every log-weight exactly 0.
                (hex::decode(POOL_B).unwrap(), vec![0.0f32; 100]),
            ],
            reward_pot: REWARD_POT,
        };

        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        encode_non_myopic(&mut enc, &nm);

        let expected = concat!(
            "82", // NonMyopic = array(2)
            "a2", // likelihoodsNM = DEFINITE map(2)
            "581c55cf8ff54601445d6cfde29af421492606909808d27f7fa2907b7b39",
            "9f", // Likelihood = INDEFINITE array
            "fa00000000fa43548690fa439b826cfa43bbd7cafa43d3ea4afa43e712f8fa43f6f8a6fa440245a5",
            "fa44083022fa440d6d73fa4412204ffa441661eafa441a452afa441dd892fa4421278afa44243b31",
            "fa44271aeffa4429ccdcfa442c560efa442ebacafa4430feb4fa443324e9fa4435301afa4437229c",
            "fa4438fe7cfa443ac587fa443c7954fa443e1b4efa443facb8fa44412eb4fa4442a246fa4444085b",
            "fa444561c8fa4446af4ffa4447f1a1fa4449295ffa444a571efa444b7b66fa444c96b5fa444da97e",
            "fa444eb42cfa444fb722fa4450b2bdfa4451a752fa44529530fa44537ca2fa44545deffa44553956",
            "fa44560f16fa4456df66fa4457aa7dfa4458708efa445931c8fa4459ee58fa445aa669fa445b5a22",
            "fa445c09aafa445cb525fa445d5cb4fa445e0078fa445ea090fa445f3d19fa445fd62efa44606bea",
            "fa4460fe66fa44618dbafa446219fcfa4462a343fa446329a3fa4463ad31fa44642dfefa4464ac1f",
            "fa446527a3fa4465a09bfa44661719fa44668b2afa4466fcdefa44676c42fa4467d965fa44684453",
            "fa4468ad19fa446913c3fa4469785cfa4469daf0fa446a3b8afa446a9a33fa446af6f6fa446b51dc",
            "fa446baaeefa446c0236fa446c57bcfa446cab88fa446cfda2fa446d4e13fa446d9ce1fa446dea13",
            "fa446e35b2fa446e7fc2fa446ec84cfa446f0f55",
            "ff", // break
            "581caf8ada6478a95a98d2e4329b93d1d3905bfd4eab9a28834c51e83365",
            "9f",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
            "fa00000000fa00000000fa00000000fa00000000",
            "ff",
            "1b00000cb24d4afced", // rewardPotNM
        );

        assert_eq!(
            hex::encode(&buf),
            expected,
            "NonMyopic bytes must equal cardano-node 11.0.1's own reply for the \
             same values — if a node bump changed this, RE-CAPTURE and update the \
             fixture deliberately rather than adjusting the encoder to match"
        );
    }

    /// A real cardano-node 11.2.2 `NewEpochState` (see
    /// `dugite-serialization/tests/fixtures/README-cardano-node-11.2.2.md`).
    const CARDANO_NODE_11_2_2_NEW_EPOCH_STATE: &[u8] = include_bytes!(
        "../../../../dugite-serialization/tests/fixtures/cardano_node_11_2_2_devnet_epoch4_new_epoch_state.cbor"
    );

    /// The `SnapShots` element of an `EpochState`, of its own (`before` is `None`) or in a
    /// `NewEpochState` after so many fields: 3 in cardano-node 11.2, 4 in 12.0.1.
    fn snapshots_slice(bytes: &[u8], before: Option<usize>) -> &[u8] {
        let mut d = Decoder::new(bytes);
        if let Some(before) = before {
            assert_eq!(d.array().unwrap(), Some(7));
            for _ in 0..before {
                d.skip().unwrap();
            }
        }
        assert_eq!(d.array().unwrap(), Some(4)); // EpochState
        d.skip().unwrap(); // AccountState
        d.skip().unwrap(); // LedgerState
        let start = d.position();
        d.skip().unwrap(); // SnapShots
        &bytes[start..d.position()]
    }

    /// Read one `SnapShot` (`array(2)[activeStake, stakePoolsSnapShot]`) into the
    /// encoder's own input type, from real bytes.
    fn read_snap_shot(d: &mut Decoder<'_>) -> crate::node::n2c_query::types::SnapshotStakeData {
        use crate::node::n2c_query::types::{PoolSnapshotEntry, SnapshotStakeData};
        assert_eq!(d.array().unwrap(), Some(2));
        let mut stake_entries = Vec::new();
        for _ in 0..d.map().unwrap().unwrap() {
            assert_eq!(d.array().unwrap(), Some(2));
            let ty = d.u8().unwrap();
            let cred = d.bytes().unwrap().try_into().unwrap();
            assert_eq!(d.array().unwrap(), Some(2));
            let lovelace = d.u64().unwrap();
            let pool = d.bytes().unwrap().try_into().unwrap();
            stake_entries.push((ty, cred, lovelace, pool));
        }
        let rational = |d: &mut Decoder<'_>| {
            assert_eq!(d.tag().unwrap().as_u64(), 30);
            assert_eq!(d.array().unwrap(), Some(2));
            (d.u64().unwrap(), d.u64().unwrap())
        };
        let mut pool_entries = Vec::new();
        for _ in 0..d.map().unwrap().unwrap() {
            let pool_id = d.bytes().unwrap().to_vec();
            assert_eq!(
                d.array().unwrap(),
                Some(11),
                "StakePoolSnapShot is 11 fields"
            );
            let stake = d.u64().unwrap();
            let (ratio_num, ratio_den) = rational(d);
            let ratio_den = ratio_den.into();
            assert_eq!(d.tag().unwrap().as_u64(), 258);
            let mut self_delegated_owners = Vec::new();
            for _ in 0..d.array().unwrap().unwrap() {
                self_delegated_owners.push(d.bytes().unwrap().to_vec());
            }
            let self_delegated_owners_stake = d.u64().unwrap();
            let vrf_keyhash = d.bytes().unwrap().to_vec();
            assert_eq!(d.array().unwrap(), Some(0), "spssBlsKey is SNothing");
            let pledge = d.u64().unwrap();
            let cost = d.u64().unwrap();
            let (margin_num, margin_den) = rational(d);
            let num_delegators = d.u64().unwrap();
            assert_eq!(d.array().unwrap(), Some(2));
            let account_is_script = d.u8().unwrap() == 1;
            let account_hash28 = d.bytes().unwrap().to_vec();
            pool_entries.push(PoolSnapshotEntry {
                pool_id,
                stake,
                ratio_num,
                ratio_den,
                self_delegated_owners,
                self_delegated_owners_stake,
                vrf_keyhash,
                pledge,
                cost,
                margin_num,
                margin_den,
                num_delegators,
                account_is_script,
                account_hash28,
                bls_key: None,
            });
        }
        SnapshotStakeData {
            epoch: 0,
            stake_entries,
            pool_entries,
            leios: Default::default(),
        }
    }

    /// The mark, set and go `SnapshotStakeData` and the fee of a real 11.2.x
    /// `SnapShots`, read through its wrappers.
    fn read_snapshots(
        snapshots: &[u8],
    ) -> ([crate::node::n2c_query::types::SnapshotStakeData; 3], i128) {
        let mut d = Decoder::new(snapshots);
        assert_eq!(d.array().unwrap(), Some(4));
        assert_eq!(d.array().unwrap(), Some(3), "MarkSnapShot");
        let mut mark = read_snap_shot(&mut d);
        mark.epoch = d.u64().unwrap();
        assert_eq!(d.u64().unwrap(), 0, "msLeiosCommitteeSize");
        assert_eq!(d.array().unwrap(), Some(2), "SetSnapShot");
        let set = read_snap_shot(&mut d);
        assert_eq!(d.array().unwrap(), Some(0), "an empty LeiosCommittee");
        assert_eq!(d.array().unwrap(), Some(1), "GoSnapShot");
        let go = read_snap_shot(&mut d);
        let fee = d.u64().unwrap().into();
        ([mark, set, go], fee)
    }

    /// A Haskell `Map` is written in key order: the entries dugite holds come from a
    /// hash map, so the encoder must sort them. A live dugite follower and a real
    /// cardano-node 11.2.2 on one chain at one epoch held the same 20 entries in
    /// different order. Fed the real capture's entries REVERSED, the bytes are still
    /// the real ones; and a script credential sorts before every key credential
    /// (`data Credential = ScriptHashObj | KeyHashObj`, derived `Ord`).
    #[test]
    fn snapshot_maps_are_written_in_haskell_key_order() {
        let real = snapshots_slice(CARDANO_NODE_11_2_2_NEW_EPOCH_STATE, Some(3));
        let ([mut mark, mut set, mut go], fee) = read_snapshots(real);
        for s in [&mut mark, &mut set, &mut go] {
            s.stake_entries.reverse();
            s.pool_entries.reverse();
        }
        let real = with_max_key_age(real);
        let mut buf = Vec::new();
        encode_snapshots(&mut minicbor::Encoder::new(&mut buf), &mark, &set, &go, fee);
        assert_eq!(hex::encode(&buf), hex::encode(real));

        // Script (tag 1) before key (tag 0), then by hash bytes.
        let snap = SnapshotStakeData {
            epoch: 7,
            stake_entries: vec![
                (0, [0x01; 28], 1, [0xAA; 28]),
                (1, [0xFF; 28], 2, [0xAA; 28]),
                (0, [0x00; 28], 3, [0xAA; 28]),
            ],
            pool_entries: vec![],
            leios: Default::default(),
        };
        let mut buf = Vec::new();
        encode_snap_shot(&mut minicbor::Encoder::new(&mut buf), &snap);
        let mut d = Decoder::new(&buf);
        d.array().unwrap();
        assert_eq!(d.map().unwrap(), Some(3));
        let mut keys = Vec::new();
        for _ in 0..3 {
            d.array().unwrap();
            let ty = d.u8().unwrap();
            let h = d.bytes().unwrap()[0];
            d.skip().unwrap();
            keys.push((ty, h));
        }
        assert_eq!(keys, vec![(1, 0xFF), (0, 0x00), (0, 0x01)]);
    }

    fn synthetic_pool(id: u8) -> crate::node::n2c_query::types::PoolSnapshotEntry {
        crate::node::n2c_query::types::PoolSnapshotEntry {
            pool_id: vec![id; 28],
            stake: 1,
            ratio_num: 1,
            ratio_den: 1,
            self_delegated_owners: vec![],
            self_delegated_owners_stake: 0,
            vrf_keyhash: vec![0x11; 32],
            pledge: 0,
            cost: 0,
            margin_num: 0,
            margin_den: 1,
            num_delegators: 1,
            account_is_script: false,
            account_hash28: vec![0x22; 28],
            bls_key: None,
        }
    }

    /// Haskell writes a `VMap` through `variableMapLenEncoding`: a definite header up to
    /// 23 entries and an indefinite map (`bf .. ff`) above (`Encoder.hs` L433-443;
    /// `ActiveStake` and the pool map are both `VMap`s, `State/Stake.hs` L146-149,
    /// `SnapShots.hs` L323, `EncCBOR.hs` L330-334, cardano-ledger 95b369053fd3). 23 entries
    /// stay definite; 24 are indefinite, for the stake map and the pool map alike.
    #[test]
    fn snapshot_maps_switch_to_the_indefinite_form_above_23_entries() {
        for (n, indefinite) in [(23usize, false), (24, true)] {
            let snap = SnapshotStakeData {
                epoch: 7,
                stake_entries: (0..n as u8)
                    .map(|i| (0u8, [i; 28], 1, [0xAA; 28]))
                    .collect(),
                pool_entries: (0..n as u8).map(synthetic_pool).collect(),
                leios: Default::default(),
            };
            let mut buf = Vec::new();
            encode_snap_shot(&mut minicbor::Encoder::new(&mut buf), &snap);
            let mut d = Decoder::new(&buf);
            assert_eq!(d.array().unwrap(), Some(2));
            // Stake map.
            let start = d.position();
            d.skip().unwrap();
            let end = d.position();
            let header = buf[start];
            assert_eq!(
                header == 0xbf,
                indefinite,
                "{n} stake entries: header {header:#x}"
            );
            assert_eq!(buf[end - 1] == 0xff, indefinite, "{n} stake entries: break");
            // Pool map.
            let start = d.position();
            d.skip().unwrap();
            let end = d.position();
            assert_eq!(
                buf[start] == 0xbf,
                indefinite,
                "{n} pools: header {:#x}",
                buf[start]
            );
            assert_eq!(buf[end - 1] == 0xff, indefinite, "{n} pools: break");
            assert_eq!(end, buf.len());
        }
    }

    /// `spssSelfDelegatedOwners` is a `Set`: `encodeSet` writes tag 258 then
    /// `variableListLenEncoding`, a definite array up to 23 owners and an indefinite
    /// one (`9f .. ff`) above (`Encoder.hs` L458-491, `EncCBOR.hs` L321-322,
    /// `SnapShots.hs` L189/L286, cardano-ledger 95b369053fd3). Driven through the
    /// `DebugEpochState` query encoder, the path a client's `query ledger-state`
    /// reaches, for a pool with 23 and with 24 owners, given in reverse order.
    #[test]
    fn snapshot_pool_owners_set_switches_to_indefinite_above_23() {
        for (n, indefinite) in [(23usize, false), (24, true)] {
            let mut pool = synthetic_pool(0x10);
            pool.self_delegated_owners = (0..n as u8).rev().map(|i| vec![i; 28]).collect();
            let snap = SnapshotStakeData {
                epoch: 7,
                stake_entries: vec![],
                pool_entries: vec![pool],
                leios: Default::default(),
            };
            let result = QueryResult::DebugEpochState {
                ledger_detail: Default::default(),
                treasury: 0,
                reserves: 0,
                snap_mark: Box::new(snap.clone()),
                snap_set: Box::new(SnapshotStakeData::default()),
                snap_go: Box::new(SnapshotStakeData::default()),
                snap_fee: 0,
                gov: Box::new(crate::node::n2c_query::types::GovStateSnapshot::default()),
                retiring: vec![],
                dreps: vec![],
                committee: Box::new(CommitteeSnapshot::default()),
                gen_delegs: vec![],
                non_myopic: Box::new(crate::node::n2c_query::types::NonMyopicSnapshot::default()),
            };
            let encoded = encode_query_result(&result);
            let snaps = snapshots_slice(&encoded[3..], None);
            let mut d = Decoder::new(snaps);
            assert_eq!(d.array().unwrap(), Some(4)); // SnapShots
            assert_eq!(d.array().unwrap(), Some(4)); // MarkSnapShot
            assert_eq!(d.array().unwrap(), Some(2)); // SnapShot
            d.skip().unwrap(); // activeStake
            assert_eq!(d.map().unwrap(), Some(1)); // pools
            d.bytes().unwrap(); // pool id
            assert_eq!(d.array().unwrap(), Some(11));
            d.skip().unwrap(); // spssStake
            d.skip().unwrap(); // spssStakeRatio
            assert_eq!(d.tag().unwrap(), minicbor::data::Tag::new(258));
            let header = snaps[d.position()];
            let start = d.position();
            let len = d.array().unwrap();
            let mut owners = Vec::new();
            if indefinite {
                assert_eq!(header, 0x9f, "{n} owners: header {header:#x}");
                assert_eq!(len, None);
                while d.datatype().unwrap() != minicbor::data::Type::Break {
                    owners.push(d.bytes().unwrap()[0]);
                }
                assert_eq!(snaps[d.position()], 0xff, "{n} owners: break");
            } else {
                assert_eq!(header, 0x80 + n as u8, "{n} owners: header {header:#x}");
                assert_eq!(len, Some(n as u64));
                for _ in 0..n {
                    owners.push(d.bytes().unwrap()[0]);
                }
            }
            assert!(d.position() > start);
            // A Set is written in key order.
            assert_eq!(owners, (0..n as u8).collect::<Vec<_>>(), "{n} owners order");
        }
    }

    /// The pool map is written in `KeyHash` order whatever order the pools come in.
    #[test]
    fn snapshot_pools_are_written_in_pool_id_order() {
        let snap = SnapshotStakeData {
            epoch: 7,
            stake_entries: vec![],
            pool_entries: vec![
                synthetic_pool(0x30),
                synthetic_pool(0x10),
                synthetic_pool(0x20),
            ],
            leios: Default::default(),
        };
        let mut buf = Vec::new();
        encode_snap_shot(&mut minicbor::Encoder::new(&mut buf), &snap);
        let mut d = Decoder::new(&buf);
        d.array().unwrap();
        assert_eq!(d.map().unwrap(), Some(0));
        assert_eq!(d.map().unwrap(), Some(3));
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(d.bytes().unwrap()[0]);
            d.skip().unwrap();
        }
        assert_eq!(ids, vec![0x10, 0x20, 0x30]);
    }

    /// The `SnapShots` of cardano-node 11.2 as 12.0.1 writes them in Conway: `MarkSnapShot` has a
    /// fourth field, `msLeiosMaxKeyAge`, which is 0 (`State/SnapShots.hs` L417-426).
    fn with_max_key_age(snapshots: &[u8]) -> Vec<u8> {
        let mut d = Decoder::new(snapshots);
        assert_eq!(d.array().unwrap(), Some(4));
        let mark = d.position();
        assert_eq!(d.array().unwrap(), Some(3));
        for _ in 0..3 {
            d.skip().unwrap();
        }
        let end = d.position();
        let mut out = snapshots[..mark].to_vec();
        out.push(0x84);
        out.extend_from_slice(&snapshots[mark + 1..end]);
        out.push(0);
        out.extend_from_slice(&snapshots[end..]);
        out
    }

    /// F1/F2: the `SnapShots` bytes dugite writes are the bytes a real cardano-node
    /// 11.2.2 wrote, with the field that 12.0.1 has more. The snapshots are read out of the real capture (a one-pool,
    /// 20-delegator devnet at epoch 4), written back through `encode_snapshots`,
    /// and compared byte for byte, wrappers, mark epoch, committee, 11-field pools
    /// and all. Then the same through the two real query encoders, so a regression in
    /// either wiring site is caught too.
    ///
    /// THIS TEST EXISTS TO FAIL LOUDLY ON A NODE BUMP. If a future cardano-node
    /// changes this shape, RE-CAPTURE from the new node and update the fixture
    /// deliberately, never adjust the encoder until the test passes again.
    #[test]
    fn snapshots_bytes_match_a_real_cardano_node_capture() {
        let real = snapshots_slice(CARDANO_NODE_11_2_2_NEW_EPOCH_STATE, Some(3));
        let ([mark, set, go], fee) = read_snapshots(real);
        assert_eq!(mark.epoch, 4, "the capture is at epoch 4");
        assert_eq!(mark.pool_entries.len(), 1);
        assert_eq!(mark.stake_entries.len(), 20);

        let real = with_max_key_age(real);
        let mut buf = Vec::new();
        encode_snapshots(&mut minicbor::Encoder::new(&mut buf), &mark, &set, &go, fee);
        assert_eq!(
            hex::encode(&buf),
            hex::encode(&real),
            "SnapShots bytes must equal cardano-node's own"
        );

        // Through the query encoders (DebugNewEpochState, DebugEpochState).
        let gov = || Box::new(crate::node::n2c_query::types::GovStateSnapshot::default());
        let new_epoch_state = QueryResult::DebugNewEpochState {
            ledger_detail: Default::default(),
            epoch: 4,
            blocks_made_prev: vec![],
            blocks_made_cur: vec![],
            treasury: 0,
            reserves: 0,
            snap_mark: Box::new(mark.clone()),
            snap_set: Box::new(set.clone()),
            snap_go: Box::new(go.clone()),
            snap_fee: fee,
            gov: gov(),
            retiring: vec![],
            dreps: vec![],
            committee: Box::new(CommitteeSnapshot::default()),
            gen_delegs: vec![],
            non_myopic: Box::new(crate::node::n2c_query::types::NonMyopicSnapshot::default()),
            possible_reward_update: std::sync::Arc::new(
                crate::node::n2c_query::types::PossibleRewardUpdateSnapshot::default(),
            ),
        };
        let encoded = encode_query_result(&new_epoch_state);
        // MsgResult array(2), 4, HFC array(1), then the NewEpochState.
        let nes = &encoded[3..];
        assert_eq!(
            hex::encode(snapshots_slice(nes, Some(4))),
            hex::encode(&real),
            "DebugNewEpochState writes the same SnapShots"
        );
        let epoch_state = QueryResult::DebugEpochState {
            ledger_detail: Default::default(),
            treasury: 0,
            reserves: 0,
            snap_mark: Box::new(mark),
            snap_set: Box::new(set),
            snap_go: Box::new(go),
            snap_fee: fee,
            gov: gov(),
            retiring: vec![],
            dreps: vec![],
            committee: Box::new(CommitteeSnapshot::default()),
            gen_delegs: vec![],
            non_myopic: Box::new(crate::node::n2c_query::types::NonMyopicSnapshot::default()),
        };
        let encoded = encode_query_result(&epoch_state);
        assert_eq!(
            hex::encode(snapshots_slice(&encoded[3..], None)),
            hex::encode(&real),
            "DebugEpochState writes the same SnapShots"
        );
    }

    /// The origin case: no pools, so no active stake. `pdTotalActiveStake` is a `NonZero Coin`,
    /// and a client cannot decode 0.
    #[test]
    fn pool_distr_total_active_stake_is_never_encoded_as_zero() {
        let encoded = encode_query_result(&QueryResult::PoolDistr2 {
            pools: vec![],
            total_active_stake: 0,
        });
        assert_eq!(hex::encode(encoded), "82048182a001");
    }

    /// GOLDEN (#977): `futurePParams` must encode as a real tagged sum.
    ///
    /// Shapes verified against real preview epoch-1259 bytes by
    /// `dugite-serialization`'s `decode_future_pparams`:
    ///
    /// ```text
    /// NoPParamsUpdate            -> array(1) [0]
    /// DefinitePParamsUpdate pp   -> array(2) [1, pp]
    /// PotentialPParamsUpdate m   -> array(2) [2, <array(0) | array(1) [pp]>]
    /// ```
    ///
    /// This was hardcoded to tag 0 — right for the LATER part of every epoch
    /// and wrong for the earlier part, which on mainnet is the first ~40%.
    #[test]
    fn golden_future_pparams_encodes_all_three_variants() {
        use crate::node::n2c_query::types::{GovStateSnapshot, ProtocolParamsSnapshot};

        fn gov_with(tag: u8, payload: bool) -> GovStateSnapshot {
            let pp = Box::new(ProtocolParamsSnapshot::default());
            GovStateSnapshot {
                proposals: Vec::new(),
                committee: CommitteeSnapshot::default(),
                constitution_url: String::new(),
                constitution_hash: vec![0u8; 32],
                constitution_script: None,
                cur_pparams: pp.clone(),
                enact_cur_pparams: pp.clone(),
                prev_pparams: pp.clone(),
                enacted_pparam_update: None,
                enacted_hard_fork: None,
                enacted_committee: None,
                enacted_constitution: None,
                enact_state: Default::default(),
                future_pparams_tag: tag,
                future_pparams: payload.then_some(pp),
                pulser_proposals: Vec::new(),
                pulser_drep_distr: Vec::new(),
                pulser_drep_state: Vec::new(),
                pulser_pool_distr: Vec::new(),
                ratify_enacted: Vec::new(),
                ratify_expired: Vec::new(),
                ratify_delayed: false,
            }
        }

        /// Locate the futurePParams element by DECODING the GovState array up
        /// to index 5, rather than by byte-offset arithmetic that would drift
        /// silently if an earlier field changed size.
        fn future_pparams_bytes(gov: &GovStateSnapshot) -> Vec<u8> {
            let encoded = encode_query_result(&QueryResult::GovState(Box::new(gov.clone())));
            let inner = strip_wrappers_for_test(&encoded);
            let mut dec = Decoder::new(&inner);
            dec.array().unwrap();
            for _ in 0..5 {
                dec.skip().unwrap();
            }
            let start = dec.position();
            dec.skip().unwrap();
            inner[start..dec.position()].to_vec()
        }

        assert_eq!(
            future_pparams_bytes(&gov_with(0, false)),
            vec![0x81, 0x00],
            "NoPParamsUpdate"
        );
        assert_eq!(
            future_pparams_bytes(&gov_with(2, false)),
            vec![0x82, 0x02, 0x80],
            "PotentialPParamsUpdate Nothing"
        );

        let potential_just = future_pparams_bytes(&gov_with(2, true));
        assert_eq!(
            &potential_just[..3],
            &[0x82, 0x02, 0x81],
            "PotentialPParamsUpdate Just wraps the params in a StrictMaybe array(1)"
        );

        let definite = future_pparams_bytes(&gov_with(1, true));
        assert_eq!(&definite[..2], &[0x82, 0x01], "DefinitePParamsUpdate");
        assert_ne!(
            definite[2], 0x81,
            "Definite carries the params DIRECTLY — no StrictMaybe wrapper, \
             unlike Potential"
        );

        // A Definite with no payload is not representable upstream; degrade to
        // NoPParamsUpdate rather than emit a frame cardano-cli cannot decode.
        assert_eq!(
            future_pparams_bytes(&gov_with(1, false)),
            vec![0x81, 0x00],
            "Definite without params degrades to NoPParamsUpdate"
        );
    }

    /// #992 — `GetGovState`'s embedded `DRepPulsingState` must carry the REAL
    /// pulser, and its `RatifyState` half must be byte-identical to the one
    /// `GetRatifyState` (tag 32) serves.
    ///
    /// Both were hand-written: tag 32 encoded the real values while tag 24
    /// encoded a hardcoded empty pulser next to a second copy of `EnactState`.
    /// Nothing compared them, and on a devnet where nothing is enacting the
    /// empty answer is indistinguishable from the right one — the #977 shape.
    /// Asserting the BYTES match is what makes the drift inexpressible; it
    /// fails whichever copy someone edits.
    #[test]
    fn gov_state_embeds_the_same_ratify_state_tag_32_serves() {
        use crate::node::n2c_query::types::{
            GovActionId, GovStateSnapshot, ProposalSnapshot, ProtocolParamsSnapshot,
        };

        let enacted_id = GovActionId {
            tx_id: vec![0xAA; 32],
            action_index: 0,
        };
        let expired_id = GovActionId {
            tx_id: vec![0xBB; 32],
            action_index: 3,
        };
        let proposal = ProposalSnapshot {
            tx_id: vec![0xAA; 32],
            action_index: 0,
            action_type: "InfoAction".to_string(),
            proposed_epoch: 40,
            expires_epoch: 46,
            yes_votes: 5,
            no_votes: 1,
            abstain_votes: 0,
            deposit: 100_000_000_000,
            return_addr: vec![0xe0; 29],
            anchor_url: "https://example.invalid/a.json".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: dugite_primitives::transaction::GovAction::InfoAction,
            committee_votes: Vec::new(),
            drep_votes: Vec::new(),
            spo_votes: Vec::new(),
        };

        let pp = Box::new(ProtocolParamsSnapshot::default());
        let gov = GovStateSnapshot {
            proposals: Vec::new(),
            committee: CommitteeSnapshot::default(),
            constitution_url: String::new(),
            constitution_hash: vec![0u8; 32],
            constitution_script: None,
            cur_pparams: pp.clone(),
            enact_cur_pparams: pp.clone(),
            prev_pparams: pp,
            enacted_pparam_update: None,
            enacted_hard_fork: None,
            enacted_committee: None,
            enacted_constitution: None,
            enact_state: Default::default(),
            future_pparams_tag: 2,
            future_pparams: None,
            pulser_proposals: vec![proposal.clone()],
            pulser_drep_distr: Vec::new(),
            pulser_drep_state: Vec::new(),
            pulser_pool_distr: Vec::new(),
            ratify_enacted: vec![(proposal, enacted_id)],
            ratify_expired: vec![expired_id],
            ratify_delayed: true,
        };

        // Element 6 of ConwayGovState is the DRepPulsingState: array(2)
        // [PulsingSnapshot, RatifyState].
        let encoded = encode_query_result(&QueryResult::GovState(Box::new(gov.clone())));
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap();
        for _ in 0..6 {
            dec.skip().unwrap();
        }
        let pulser_start = dec.position();
        dec.skip().unwrap();
        let pulser = &inner[pulser_start..dec.position()];

        let mut pd = Decoder::new(pulser);
        assert_eq!(pd.array().unwrap(), Some(2), "DRComplete is array(2)");
        let snap_start = pd.position();
        pd.skip().unwrap();
        let snap = &pulser[snap_start..pd.position()];
        let rs_start = pd.position();
        pd.skip().unwrap();
        let embedded_ratify = &pulser[rs_start..pd.position()];

        // The PulsingSnapshot half must carry the frozen candidate set, not an
        // empty placeholder.
        let mut sd = Decoder::new(snap);
        assert_eq!(sd.array().unwrap(), Some(4), "PulsingSnapshot is array(4)");
        assert_eq!(
            sd.array().unwrap(),
            Some(1),
            "psProposals must carry the pulser's frozen proposals, not array(0)"
        );

        // And the RatifyState half must be exactly what tag 32 serves.
        let tag32 = encode_query_result(&QueryResult::RatifyState {
            gov: Box::new(gov.clone()),
            enacted: gov.ratify_enacted.clone(),
            expired: gov.ratify_expired.clone(),
            delayed: gov.ratify_delayed,
        });
        let tag32_inner = strip_wrappers_for_test(&tag32);
        assert_eq!(
            embedded_ratify,
            tag32_inner.as_slice(),
            "GetGovState's embedded RatifyState must be byte-identical to \
             GetRatifyState's (#992)"
        );

        // Belt and braces: the values really are non-empty, so the equality
        // above is not two empty encodings agreeing.
        let mut rd = Decoder::new(embedded_ratify);
        assert_eq!(rd.array().unwrap(), Some(4), "RatifyState is array(4)");
        rd.skip().unwrap(); // EnactState
        assert_eq!(rd.array().unwrap(), Some(1), "rsEnacted carries one action");
        // …and that action is a bare GovActionState (array(7)), NOT a
        // [GovActionState, GovActionId] pair. Asserting only the count is what
        // let #993 through: both shapes give a one-element Seq.
        assert_eq!(
            rd.array().unwrap(),
            Some(7),
            "each rsEnacted element is a bare GovActionState — the id is its \
             field [0], not a sibling (#993)"
        );
        rd.skip().unwrap(); // gasId
        for _ in 0..6 {
            rd.skip().unwrap();
        }
        assert_eq!(rd.tag().unwrap().as_u64(), 258, "rsExpired is a tagged set");
        assert_eq!(rd.array().unwrap(), Some(1), "rsExpired carries one id");
        rd.skip().unwrap();
        assert!(rd.bool().unwrap(), "rsDelayed must be the real value");
    }

    /// `ensWithdrawals` (EnactState field [5]) must be derived from every
    /// `TreasuryWithdrawals` action in `rsEnacted`, not hardcoded empty.
    ///
    /// Oracle-verified against `mkEnactState` / RATIFY's ENACT fold
    /// (`Conway/Governance/Internal.hs`): the map accumulates via
    /// `Map.unionWith (<>)` across every accepted `TreasuryWithdrawals`
    /// action in the pass, keyed by `Credential Staking` (not the raw
    /// 29-byte reward account), and is visible for the REST of the epoch —
    /// not just transiently during ratification.
    #[test]
    fn ratify_state_ens_withdrawals_from_enacted_treasury_withdrawals() {
        use crate::node::n2c_query::types::{
            CommitteeSnapshot, GovActionId, GovStateSnapshot, ProposalSnapshot,
            ProtocolParamsSnapshot,
        };
        use dugite_primitives::transaction::GovAction;
        use dugite_primitives::value::Lovelace;
        use std::collections::BTreeMap;

        let key_account = {
            let mut a = vec![0xe0u8]; // key-hash reward account header
            a.extend_from_slice(&[0x11; 28]);
            a
        };
        let script_account = {
            let mut a = vec![0xf1u8]; // script-hash reward account header
            a.extend_from_slice(&[0x22; 28]);
            a
        };
        let mut withdrawals_a: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        withdrawals_a.insert(key_account.clone(), Lovelace(1_000_000));
        withdrawals_a.insert(script_account.clone(), Lovelace(2_000_000));

        // A second accepted action re-pays the SAME key credential — must
        // SUM (Map.unionWith (<>)), not overwrite.
        let mut withdrawals_b: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        withdrawals_b.insert(key_account.clone(), Lovelace(500_000));

        let make_proposal = |idx: u32, withdrawals: BTreeMap<Vec<u8>, Lovelace>| ProposalSnapshot {
            tx_id: vec![0xAA; 32],
            action_index: idx,
            action_type: "TreasuryWithdrawals".to_string(),
            proposed_epoch: 10,
            expires_epoch: 16,
            yes_votes: 5,
            no_votes: 0,
            abstain_votes: 0,
            deposit: 100_000_000_000,
            return_addr: vec![0xe0; 29],
            anchor_url: "https://example.invalid/w.json".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: None,
            },
            committee_votes: Vec::new(),
            drep_votes: Vec::new(),
            spo_votes: Vec::new(),
        };
        let proposal_a = make_proposal(0, withdrawals_a);
        let proposal_b = make_proposal(1, withdrawals_b);
        let id_a = GovActionId {
            tx_id: vec![0xAA; 32],
            action_index: 0,
        };
        let id_b = GovActionId {
            tx_id: vec![0xAA; 32],
            action_index: 1,
        };

        let pp = Box::new(ProtocolParamsSnapshot::default());
        let gov = GovStateSnapshot {
            proposals: Vec::new(),
            committee: CommitteeSnapshot::default(),
            constitution_url: String::new(),
            constitution_hash: vec![0u8; 32],
            constitution_script: None,
            cur_pparams: pp.clone(),
            enact_cur_pparams: pp.clone(),
            prev_pparams: pp,
            enacted_pparam_update: None,
            enacted_hard_fork: None,
            enacted_committee: None,
            enacted_constitution: None,
            enact_state: Default::default(),
            future_pparams_tag: 0,
            future_pparams: None,
            pulser_proposals: Vec::new(),
            pulser_drep_distr: Vec::new(),
            pulser_drep_state: Vec::new(),
            pulser_pool_distr: Vec::new(),
            ratify_enacted: vec![(proposal_a, id_a), (proposal_b, id_b)],
            ratify_expired: Vec::new(),
            ratify_delayed: false,
        };

        let encoded = encode_query_result(&QueryResult::RatifyState {
            gov: Box::new(gov.clone()),
            enacted: gov.ratify_enacted.clone(),
            expired: gov.ratify_expired.clone(),
            delayed: gov.ratify_delayed,
        });
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(4), "RatifyState is array(4)");

        // [0] EnactState = array(7): walk to field [5] = ensWithdrawals.
        assert_eq!(dec.array().unwrap(), Some(7), "EnactState is array(7)");
        for _ in 0..5 {
            dec.skip().unwrap(); // committee, constitution, curPParams, prevPParams, treasury
        }
        let map_len = dec
            .map()
            .unwrap()
            .expect("ensWithdrawals is a definite map");
        assert_eq!(
            map_len, 2,
            "ensWithdrawals must contain both credentials, not be hardcoded empty"
        );
        let mut entries: Vec<(u8, Vec<u8>, u64)> = Vec::new();
        for _ in 0..map_len {
            dec.array().unwrap(); // Credential = array(2)
            let cred_type = dec.u8().unwrap();
            let hash = dec.bytes().unwrap().to_vec();
            let coin = dec.u64().unwrap();
            entries.push((cred_type, hash, coin));
        }
        entries.sort();
        assert_eq!(
            entries,
            vec![
                (0u8, vec![0x11; 28], 1_500_000u64), // key credential: 1_000_000 + 500_000 summed
                (1u8, vec![0x22; 28], 2_000_000u64), // script credential
            ],
            "amounts for a credential repeated across accepted actions must sum, \
             and the account header byte must be resolved into the right \
             Credential discriminator (0=key, 1=script)"
        );
    }

    /// GetFuturePParams (tag 33) — oracle-verified as a bare `Maybe (PParams
    /// era)` (`array(0)`/`array(1)[pp]`), a DIFFERENT shape from the 3-way
    /// `FuturePParams` sum embedded in `GetGovState`. Before this fix the
    /// handler was hardcoded to always answer `Nothing`, undetected by the
    /// `future-pparams` cli-parity check because every recorded sample
    /// happened to be genuinely empty.
    #[test]
    fn future_pparams_tag33_nothing() {
        let encoded = encode_query_result(&QueryResult::FuturePParamsResult(None));
        let inner = strip_wrappers_for_test(&encoded);
        assert_eq!(inner, vec![0x80], "Nothing = array(0)");
    }

    #[test]
    fn future_pparams_tag33_just_wraps_bare_pparams_no_extra_tag() {
        use crate::node::n2c_query::types::ProtocolParamsSnapshot;
        let pp = Box::new(ProtocolParamsSnapshot {
            min_fee_a: 44,
            min_fee_b: 155381,
            ..ProtocolParamsSnapshot::default()
        });
        let encoded = encode_query_result(&QueryResult::FuturePParamsResult(Some(pp.clone())));
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(1), "Just = array(1)");
        // The payload is the bare PParams array(31) — no 3-way sum tag, no
        // extra StrictMaybe wrapper (that shape belongs to GetGovState's
        // embedded FuturePParams field, tag 24 field [5], not this query).
        assert_eq!(
            dec.array().unwrap(),
            Some(31),
            "payload is the bare PParams array(31), not tag-wrapped"
        );
    }

    // ── Helper: strip the MsgResult [4, [result]] wrappers from a full
    //    encode_query_result() output and return just the inner payload. ──────
    fn strip_wrappers(cbor: &[u8]) -> Vec<u8> {
        let mut dec = Decoder::new(cbor);
        // [4, [payload]]
        dec.array().unwrap();
        dec.u32().unwrap(); // 4 = MsgResult tag
        dec.array().unwrap(); // HFC EitherMismatch success wrapper (array(1))
        cbor[dec.position()..].to_vec()
    }

    /// Issue #902 — DebugChainDepState must encode the 8-field PraosState that
    /// cardano-node 11.0.x requires, in the exact order from
    /// ouroboros-consensus-protocol 3.0.1.0 Praos.hs:
    ///   encodeVersion 0 $ encodeListLen 8 <> lastSlot <> oCertCounters
    ///     <> evolving <> candidate <> epoch <> previousEpoch <> lab
    ///     <> lastEpochBlock
    ///
    /// A 7-element payload is rejected by `enforceSize "PraosState" 8` with
    /// `Size mismatch when decoding PraosState. Expected 8, but found 7.`
    #[test]
    fn debug_chain_dep_state_encodes_eight_field_praos_state() {
        let epoch = vec![0x11u8; 32];
        let prev_epoch = vec![0x22u8; 32];
        let lab = vec![0x33u8; 32];
        let last_epoch_block = vec![0x44u8; 32];
        let result = QueryResult::DebugChainDepState {
            last_slot: 4242,
            last_slot_is_origin: false,
            ocert_counters: vec![(vec![0xAAu8; 28], 7)],
            evolving_nonce: vec![0x55u8; 32],
            candidate_nonce: vec![0x66u8; 32],
            epoch_nonce: epoch.clone(),
            previous_epoch_nonce: prev_epoch.clone(),
            lab_nonce: lab.clone(),
            last_epoch_block_nonce: last_epoch_block.clone(),
            leios: None,
        };
        let buf = encode_query_result(&result);
        let payload = strip_wrappers(&buf);

        let mut d = Decoder::new(&payload);
        assert_eq!(
            d.array().unwrap(),
            Some(8),
            "PraosState must be array(8) — array(7) is rejected by cardano-node 11.0.x"
        );

        // [0] lastSlot: At 4242 -> array(1)[slot]
        assert_eq!(d.array().unwrap(), Some(1));
        assert_eq!(d.u64().unwrap(), 4242);

        // [1] oCertCounters
        assert_eq!(d.map().unwrap(), Some(1));
        assert_eq!(d.bytes().unwrap(), &[0xAAu8; 28]);
        assert_eq!(d.u64().unwrap(), 7);

        // Helper: read one Nonce (array(1)[0] neutral, array(2)[1, bytes32]).
        let read_nonce = |d: &mut Decoder| -> Vec<u8> {
            let len = d.array().unwrap().unwrap();
            let tag = d.u8().unwrap();
            if len == 1 && tag == 0 {
                Vec::new()
            } else {
                d.bytes().unwrap().to_vec()
            }
        };

        assert_eq!(read_nonce(&mut d), vec![0x55u8; 32], "[2] evolving");
        assert_eq!(read_nonce(&mut d), vec![0x66u8; 32], "[3] candidate");
        assert_eq!(read_nonce(&mut d), epoch, "[4] epoch");
        assert_eq!(
            read_nonce(&mut d),
            prev_epoch,
            "[5] MUST be previousEpochNonce, between epoch and lab"
        );
        assert_eq!(read_nonce(&mut d), lab, "[6] lab");
        assert_eq!(read_nonce(&mut d), last_epoch_block, "[7] lastEpochBlock");
    }

    // ─── Stake distribution (tags 36, 37) — pool IDs must be 28 bytes ────

    #[test]
    fn test_stake_distribution_pool_id_is_28_bytes() {
        // Build a query result with a pool ID stored as 28 bytes (normal path).
        let result = QueryResult::StakeDistribution2 {
            pools: vec![StakePoolSnapshot {
                pool_id: vec![0xAB; 28],
                stake: 1_000_000,
                vrf_keyhash: vec![0u8; 32],
                total_circulation: 54_000_000_000_000_000,
                delegator_count: 1,
                bls_key: None,
            }],
            total_active_stake: 1_000_000,
        };
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: array(2)[map(1) { pool_id_bytes => array(3)[..] }, total]
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap();
        dec.map().unwrap(); // map header
        let pool_id_bytes = dec.bytes().unwrap();
        assert_eq!(
            pool_id_bytes.len(),
            28,
            "StakeDistribution2 pool_id must be 28 bytes, got {}",
            pool_id_bytes.len()
        );
    }

    #[test]
    fn test_pool_distr_pool_id_is_28_bytes() {
        let result = QueryResult::PoolDistr2 {
            pools: vec![PoolDistrEntry {
                pool_id: vec![0xCD; 28],
                stake: 500_000,
                vrf_keyhash: vec![0u8; 32],
                delegator_count: 1,
                bls_key: None,
            }],
            total_active_stake: 1_000_000,
        };
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.array().unwrap();
        dec.map().unwrap();
        let pool_id_bytes = dec.bytes().unwrap();
        assert_eq!(
            pool_id_bytes.len(),
            28,
            "PoolDistr2 pool_id must be 28 bytes, got {}",
            pool_id_bytes.len()
        );
    }

    // ─── DRep state (tag 25) — credential hashes must be 28 bytes ───────────

    #[test]
    fn test_drep_state_credential_hash_is_28_bytes() {
        let result = QueryResult::DRepState(vec![DRepSnapshot {
            credential_hash: vec![0x11; 28],
            credential_type: 0,
            deposit: 500_000_000,
            anchor_url: None,
            anchor_hash: None,
            expiry_epoch: 200,
            delegators: vec![],
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: map(1) { [cred_type, cred_hash_bytes] => DRepState }
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap(); // map header
        dec.array().unwrap(); // Credential = array(2)
        dec.u8().unwrap(); // cred type
        let cred_hash_bytes = dec.bytes().unwrap();
        assert_eq!(
            cred_hash_bytes.len(),
            28,
            "DRepState credential_hash must be 28 bytes, got {}",
            cred_hash_bytes.len()
        );
    }

    #[test]
    fn test_drep_state_delegator_hash_is_28_bytes() {
        // A DRep with one delegator. The delegator credential hash must also be 28 bytes.
        let result = QueryResult::DRepState(vec![DRepSnapshot {
            credential_hash: vec![0x22; 28],
            credential_type: 0,
            deposit: 500_000_000,
            anchor_url: None,
            anchor_hash: None,
            expiry_epoch: 200,
            delegators: vec![(0, [0x33; 28])],
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Skip past the outer map key (credential)
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();
        // Key: array(2) [type, hash]
        dec.array().unwrap();
        dec.u8().unwrap();
        dec.bytes().unwrap();
        // Value: DRepState array(4) [expiry, anchor, deposit, delegators_set]
        dec.array().unwrap();
        dec.u64().unwrap(); // expiry
        dec.array().unwrap(); // anchor SNothing = array(0)
        dec.u64().unwrap(); // deposit
        dec.tag().unwrap(); // tag(258) set
        dec.array().unwrap(); // array(1)
                              // Delegator: array(2) [type, hash]
        dec.array().unwrap();
        dec.u8().unwrap();
        let delegator_hash = dec.bytes().unwrap();
        assert_eq!(
            delegator_hash.len(),
            28,
            "DRep delegator credential hash must be 28 bytes, got {}",
            delegator_hash.len()
        );
    }

    // ─── Committee state (tag 27) — cold/hot credentials must be 28 bytes ───

    #[test]
    fn test_committee_state_cold_credential_is_28_bytes() {
        let snapshot = CommitteeSnapshot {
            state_only: vec![],
            members: vec![CommitteeMemberSnapshot {
                cold_credential: vec![0x44; 28],
                cold_credential_type: 0,
                hot_status: 0,
                resigned_anchor: None,
                hot_credential: Some(vec![0x55; 28]),
                hot_credential_type: 0,
                member_status: 0,
                expiry_epoch: Some(500),
            }],
            threshold: Some((2, 3)),
            current_epoch: 100,
        };
        // No enacted actions => the next committee is the live one, so every
        // member reports NoChangeExpected. These two tests are about credential
        // WIDTHS; the identity case keeps them measuring exactly that.
        let next = committee_after_enacted(&snapshot, &[]);
        let result = QueryResult::CommitteeState(snapshot, next, Default::default());
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: array(3) [member_map, maybe_threshold, epoch]
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap(); // array(3)
        dec.map().unwrap(); // member_map(1)
                            // Key: Credential array(2) [type, cold_hash]
        dec.array().unwrap();
        dec.u8().unwrap();
        let cold_hash = dec.bytes().unwrap();
        assert_eq!(
            cold_hash.len(),
            28,
            "CommitteeState cold credential hash must be 28 bytes, got {}",
            cold_hash.len()
        );
    }

    #[test]
    fn test_committee_state_hot_credential_is_28_bytes() {
        let snapshot = CommitteeSnapshot {
            state_only: vec![],
            members: vec![CommitteeMemberSnapshot {
                cold_credential: vec![0x66; 28],
                cold_credential_type: 0,
                hot_status: 0, // Authorized
                resigned_anchor: None,
                hot_credential: Some(vec![0x77; 28]),
                hot_credential_type: 0,
                member_status: 0,
                expiry_epoch: Some(500),
            }],
            threshold: Some((2, 3)),
            current_epoch: 100,
        };
        // No enacted actions => the next committee is the live one, so every
        // member reports NoChangeExpected. These two tests are about credential
        // WIDTHS; the identity case keeps them measuring exactly that.
        let next = committee_after_enacted(&snapshot, &[]);
        let result = QueryResult::CommitteeState(snapshot, next, Default::default());
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.array().unwrap(); // array(3)
        dec.map().unwrap(); // member_map(1)
                            // Skip map key (cold cred)
        dec.array().unwrap(); // Credential array(2)
        dec.u8().unwrap();
        dec.bytes().unwrap(); // cold hash

        // Value: CommitteeMemberState array(4)
        dec.array().unwrap();
        // [0] HotCredAuthStatus: MemberAuthorized = array(2) [0, credential]
        dec.array().unwrap(); // array(2)
        dec.u32().unwrap(); // 0 = Authorized
                            // Inner credential: array(2) [type, hot_hash]
        dec.array().unwrap();
        dec.u8().unwrap();
        let hot_hash = dec.bytes().unwrap();
        assert_eq!(
            hot_hash.len(),
            28,
            "CommitteeState hot credential hash must be 28 bytes, got {}",
            hot_hash.len()
        );
    }

    /// Minimal `ProposalSnapshot` for tests that only care about `gov_action`.
    fn sample_proposal() -> ProposalSnapshot {
        ProposalSnapshot {
            tx_id: vec![0xAA; 32],
            action_index: 0,
            action_type: "InfoAction".to_string(),
            proposed_epoch: 40,
            expires_epoch: 46,
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            deposit: 100_000_000_000,
            return_addr: vec![0xe0; 29],
            anchor_url: "https://example.invalid/a.json".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: dugite_primitives::transaction::GovAction::InfoAction,
            committee_votes: Vec::new(),
            drep_votes: Vec::new(),
            spo_votes: Vec::new(),
        }
    }

    /// #1020: `NextEpochChange` was hardcoded `NoChangeExpected`, so the four
    /// outcomes that actually carry information were unreachable.
    ///
    /// Drives ONE `UpdateCommittee` in `ratify_enacted` that simultaneously
    /// adds a member, removes a member and adjusts a third's term, plus a
    /// fourth member whose term expires this epoch, and asserts all five
    /// outcomes appear. Asserting only `NoChangeExpected`'s absence would pass
    /// against several wrong implementations.
    #[test]
    fn next_epoch_change_reports_all_five_outcomes() {
        use crate::node::n2c_query::types::CommitteeMemberSnapshot;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::{GovAction, Rational};
        use std::collections::BTreeMap;

        const CURRENT_EPOCH: u64 = 100;

        fn member(tag: u8, expiry: u64) -> CommitteeMemberSnapshot {
            CommitteeMemberSnapshot {
                cold_credential: vec![tag; 28],
                cold_credential_type: 0,
                hot_status: 1,
                resigned_anchor: None,
                hot_credential: None,
                hot_credential_type: 0,
                member_status: 0,
                expiry_epoch: Some(expiry),
            }
        }
        fn cred(tag: u8) -> Credential {
            Credential::VerificationKey(Hash28::from_bytes([tag; 28]))
        }

        let live = CommitteeSnapshot {
            state_only: vec![],
            members: vec![
                member(0xA1, 500),           // stays, untouched      -> NoChangeExpected
                member(0xA2, 500),           // removed               -> ToBeRemoved
                member(0xA3, 500),           // term changed to 900   -> TermAdjusted 900
                member(0xA4, CURRENT_EPOCH), // expires now -> ToBeExpired
            ],
            threshold: Some((2, 3)),
            current_epoch: CURRENT_EPOCH,
        };

        let mut members_to_add = BTreeMap::new();
        members_to_add.insert(cred(0xA3), 900u64); // adjust a sitting term
        members_to_add.insert(cred(0xB1), 700u64); // brand new -> ToBeEnacted
        let action = GovAction::UpdateCommittee {
            prev_action_id: None,
            members_to_remove: vec![cred(0xA2)],
            members_to_add,
            threshold: Rational {
                numerator: 3,
                denominator: 5,
            },
        };

        let mut proposal = sample_proposal();
        proposal.gov_action = action;
        let enacted = vec![(
            proposal,
            GovActionId {
                tx_id: vec![0x01; 32],
                action_index: 0,
            },
        )];

        let next = committee_after_enacted(&live, &enacted);
        let next_data = next.as_ref().expect("committee must still exist");
        assert_eq!(
            next_data.threshold,
            (3, 5),
            "UpdateCommittee REPLACES the threshold"
        );
        assert!(
            !next_data.members.contains_key(&(0u8, vec![0xA2; 28])),
            "removed member must not survive"
        );
        assert_eq!(
            next_data.members.get(&(0u8, vec![0xA3; 28])),
            Some(&900),
            "Map.union is left-biased on membersToAdd, so an add overrides a \
             surviving member's term"
        );

        let result = QueryResult::CommitteeState(live, next, Default::default());
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.array().unwrap(); // array(3)
        let n = dec.map().unwrap().unwrap();
        assert_eq!(
            n, 5,
            "the member map is the UNION of live and next committees — the \
             incoming member must appear or ToBeEnacted is unobservable"
        );

        let mut seen: BTreeMap<Vec<u8>, (u32, Option<u64>)> = BTreeMap::new();
        for _ in 0..n {
            dec.array().unwrap(); // Credential
            dec.u8().unwrap();
            let cold = dec.bytes().unwrap().to_vec();
            dec.array().unwrap(); // CommitteeMemberState array(4)
            dec.skip().unwrap(); // [0] HotCredAuthStatus
            dec.u8().unwrap(); // [1] MemberStatus
            dec.skip().unwrap(); // [2] cmsExpiration
            let arity = dec.array().unwrap().unwrap(); // [3] NextEpochChange
            let tag = dec.u32().unwrap();
            let payload = if arity == 2 {
                Some(dec.u64().unwrap())
            } else {
                None
            };
            seen.insert(cold, (tag, payload));
        }

        assert_eq!(seen[&vec![0xA1; 28]], (2, None), "A1: NoChangeExpected");
        assert_eq!(seen[&vec![0xA2; 28]], (1, None), "A2: ToBeRemoved");
        assert_eq!(
            seen[&vec![0xA3; 28]],
            (4, Some(900)),
            "A3: TermAdjusted carries the NEW term"
        );
        assert_eq!(seen[&vec![0xA4; 28]], (3, None), "A4: ToBeExpired");
        assert_eq!(seen[&vec![0xB1; 28]], (0, None), "B1: ToBeEnacted");
    }

    /// A ratified `NoConfidence` clears the committee (`ensCommittee = SNothing`),
    /// so every sitting member is `ToBeRemoved` — the `not inNext` branch.
    #[test]
    fn no_confidence_clears_the_next_committee() {
        use crate::node::n2c_query::types::CommitteeMemberSnapshot;

        let live = CommitteeSnapshot {
            state_only: vec![],
            members: vec![CommitteeMemberSnapshot {
                cold_credential: vec![0xC1; 28],
                cold_credential_type: 0,
                hot_status: 1,
                resigned_anchor: None,
                hot_credential: None,
                hot_credential_type: 0,
                member_status: 0,
                expiry_epoch: Some(500),
            }],
            threshold: Some((2, 3)),
            current_epoch: 10,
        };
        let mut proposal = sample_proposal();
        proposal.gov_action = GovAction::NoConfidence {
            prev_action_id: None,
        };
        let enacted = vec![(
            proposal,
            GovActionId {
                tx_id: vec![0x02; 32],
                action_index: 0,
            },
        )];

        let next = committee_after_enacted(&live, &enacted);
        assert!(next.is_none(), "NoConfidence sets ensCommittee to SNothing");

        let result = QueryResult::CommitteeState(live, next, Default::default());
        let inner = strip_wrappers(&encode_query_result(&result));
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap();
        assert_eq!(dec.map().unwrap(), Some(1));
        dec.array().unwrap();
        dec.u8().unwrap();
        dec.bytes().unwrap();
        dec.array().unwrap();
        dec.skip().unwrap();
        dec.u8().unwrap();
        dec.skip().unwrap();
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.u32().unwrap(), 1, "ToBeRemoved");
    }

    // ─── Stake address info (tag 10) — credential hashes must be 28 bytes ───

    #[test]
    fn test_stake_address_info_credential_is_28_bytes() {
        let result = QueryResult::StakeAddressInfo(vec![StakeAddressSnapshot {
            credential_hash: [0x88; 28],
            credential_type: 0,
            delegated_pool: Some([0x99; 28]),
            reward_balance: 1_000_000,
            active_stake: 0,
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: array(2) [delegations_map, rewards_map]
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap(); // array(2)
        dec.map().unwrap(); // delegations_map(1)
                            // Key: Credential array(2) [type, hash]
        dec.array().unwrap();
        dec.u32().unwrap(); // 0 = KeyHashObj
        let cred_hash = dec.bytes().unwrap();
        assert_eq!(
            cred_hash.len(),
            28,
            "StakeAddressInfo credential hash in delegations_map must be 28 bytes, got {}",
            cred_hash.len()
        );
    }

    // ─── Stake deleg deposits (tag 22) — credential hashes must be 28 bytes ─

    #[test]
    fn test_stake_deleg_deposits_credential_is_28_bytes() {
        let result = QueryResult::StakeDelegDeposits(vec![StakeDelegDepositEntry {
            credential_hash: [0xAA; 28],
            credential_type: 0,
            deposit: 2_000_000,
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: map(1) { array(2)[type, hash] => deposit }
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();
        dec.array().unwrap(); // Credential array(2)
        dec.u8().unwrap();
        let cred_hash = dec.bytes().unwrap();
        assert_eq!(
            cred_hash.len(),
            28,
            "StakeDelegDeposits credential hash must be 28 bytes, got {}",
            cred_hash.len()
        );
    }

    // ─── DRep stake distribution (tag 26) — DRep hashes must be 28 bytes ────

    #[test]
    fn test_drep_stake_distr_keyhash_is_28_bytes() {
        let result = QueryResult::DRepStakeDistr(vec![DRepStakeEntry {
            drep_type: 0, // KeyHash
            drep_hash: Some(vec![0xBB; 28]),
            stake: 1_000_000,
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: map(1) { DRep => stake }
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();
        // DRep: array(2) [0, hash]
        dec.array().unwrap();
        dec.u8().unwrap(); // 0 = KeyHash
        let drep_hash = dec.bytes().unwrap();
        assert_eq!(
            drep_hash.len(),
            28,
            "DRepStakeDistr KeyHash DRep hash must be 28 bytes, got {}",
            drep_hash.len()
        );
    }

    // ─── Filtered vote delegatees (tag 28) — credential hashes must be 28 B ─

    #[test]
    fn test_filtered_vote_delegatees_credential_is_28_bytes() {
        let result = QueryResult::FilteredVoteDelegatees(vec![VoteDelegateeEntry {
            credential_hash: [0xCC; 28],
            credential_type: 0,
            drep_type: 0, // KeyHash DRep
            drep_hash: Some([0xDD; 28]),
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: map(1) { Credential => DRep }
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();
        // Key: Credential array(2) [type, hash]
        dec.array().unwrap();
        dec.u8().unwrap();
        let cred_hash = dec.bytes().unwrap();
        assert_eq!(
            cred_hash.len(),
            28,
            "FilteredVoteDelegatees stake credential hash must be 28 bytes, got {}",
            cred_hash.len()
        );
    }

    #[test]
    fn test_filtered_vote_delegatees_drep_hash_is_28_bytes() {
        let result = QueryResult::FilteredVoteDelegatees(vec![VoteDelegateeEntry {
            credential_hash: [0xEE; 28],
            credential_type: 0,
            drep_type: 0, // KeyHash DRep
            drep_hash: Some([0xFF; 28]),
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();
        // Skip map key (credential)
        dec.array().unwrap(); // Credential array(2)
        dec.u8().unwrap();
        dec.bytes().unwrap();
        // Value: DRep array(2) [type, hash]
        dec.array().unwrap();
        dec.u8().unwrap(); // 0 = KeyHash
        let drep_hash = dec.bytes().unwrap();
        assert_eq!(
            drep_hash.len(),
            28,
            "FilteredVoteDelegatees DRep KeyHash must be 28 bytes, got {}",
            drep_hash.len()
        );
    }

    // ─── Stake pools set (tag 16) — pool IDs must be 28 bytes ───────────────

    #[test]
    fn test_stake_pools_set_pool_id_is_28_bytes() {
        let result = QueryResult::StakePools(vec![vec![0x12; 28]]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: tag(258) array(1) [pool_id_bytes]
        let mut dec = Decoder::new(&inner);
        dec.tag().unwrap(); // tag(258)
        dec.array().unwrap();
        let pool_id = dec.bytes().unwrap();
        assert_eq!(
            pool_id.len(),
            28,
            "StakePools pool ID must be 28 bytes, got {}",
            pool_id.len()
        );
    }

    // ─── Pool params (tag 17/19) — pool IDs and owner hashes must be 28 B ───

    #[test]
    fn test_pool_params_pool_id_is_28_bytes() {
        let result = QueryResult::PoolParams(vec![PoolParamsSnapshot {
            pool_id: vec![0x34; 28],
            vrf_keyhash: vec![0u8; 32],
            pledge: 100_000_000,
            cost: 340_000_000,
            margin_num: 5,
            margin_den: 100,
            reward_account: vec![0u8; 29],
            owners: vec![vec![0x56; 28]],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: map(1) { pool_id_bytes => PoolParams(array(9)) }
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();
        let pool_id = dec.bytes().unwrap();
        assert_eq!(
            pool_id.len(),
            28,
            "PoolParams map key (pool_id) must be 28 bytes, got {}",
            pool_id.len()
        );

        // PoolParams array(9): [operator, vrf, pledge, cost, margin, reward_acct, owners, relays, metadata]
        dec.array().unwrap(); // array(9)
        let operator = dec.bytes().unwrap(); // operator = pool_id again
        assert_eq!(
            operator.len(),
            28,
            "PoolParams operator field must be 28 bytes, got {}",
            operator.len()
        );
        dec.bytes().unwrap(); // vrf_keyhash (32 bytes — genuine hash)
        dec.u64().unwrap(); // pledge
        dec.u64().unwrap(); // cost
        dec.tag().unwrap(); // tag(30) rational for margin
        dec.array().unwrap();
        dec.u64().unwrap();
        dec.u64().unwrap();
        dec.bytes().unwrap(); // reward_account
        dec.tag().unwrap(); // tag(258) owners set
        dec.array().unwrap(); // array(1)
        let owner_hash = dec.bytes().unwrap();
        assert_eq!(
            owner_hash.len(),
            28,
            "PoolParams owner hash must be 28 bytes, got {}",
            owner_hash.len()
        );
    }

    // ─── PoolDistr2 (tags 36/37) — pool IDs must be 28 bytes ───────────────

    #[test]
    fn test_pool_distr2_pool_id_is_28_bytes() {
        let result = QueryResult::PoolDistr2 {
            pools: vec![PoolDistrEntry {
                pool_id: vec![0x78; 28],
                stake: 1_000_000,
                vrf_keyhash: vec![0u8; 32],
                delegator_count: 1,
                bls_key: None,
            }],
            total_active_stake: 2_000_000,
        };
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: array(2) [pool_map, total_active_stake]
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap(); // array(2)
        dec.map().unwrap(); // pool_map(1)
        let pool_id = dec.bytes().unwrap();
        assert_eq!(
            pool_id.len(),
            28,
            "PoolDistr2 pool_id must be 28 bytes, got {}",
            pool_id.len()
        );
    }

    // ─── Stake snapshots (tag 20) — golden vector (issue #406) ──────────────

    /// Golden vector for `GetStakeSnapshots` response encoding.
    ///
    /// Haskell's `StakeSnapshots` record encodes as `encodeListLen 4` followed by
    /// `ssStakeSnapshots` (a CBOR map from pool key hash to `StakeSnapshot`),
    /// then `ssMarkTotal`, `ssSetTotal`, `ssGoTotal` (all `NonZero Coin`).
    /// The inner `StakeSnapshot` encodes as `encodeListLen 3` of `[sMark, sSet, sGo]`.
    ///
    /// See `cardano-ledger-api`'s `Cardano.Ledger.Api.State.Query` for the reference.
    ///
    /// Layout verified: `array(4) [map(1){hash => array(3)[m,s,g]}, mark_total, set_total, go_total]`.
    #[test]
    fn test_stake_snapshots_golden_vector() {
        let result = QueryResult::StakeSnapshots(StakeSnapshotsResult {
            pools: vec![PoolStakeSnapshotEntry {
                pool_id: vec![0xAA; 28],
                mark_stake: 100,
                set_stake: 200,
                go_stake: 300,
            }],
            total_mark_stake: 1_000,
            total_set_stake: 2_000,
            total_go_stake: 3_000,
        });
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Hand-built expected bytes.
        let mut expected: Vec<u8> = Vec::new();
        expected.push(0x84); // array(4)
        expected.push(0xa1); // map(1)
        expected.extend_from_slice(&[0x58, 0x1c]); // bstr(28)
        expected.extend_from_slice(&[0xAA; 28]);
        expected.push(0x83); // array(3)
        expected.extend_from_slice(&[0x18, 100]); // uint 100
        expected.extend_from_slice(&[0x18, 200]); // uint 200
        expected.extend_from_slice(&[0x19, 0x01, 0x2c]); // uint 300 (go stake)
        expected.extend_from_slice(&[0x19, 0x03, 0xe8]); // total mark 1000
        expected.extend_from_slice(&[0x19, 0x07, 0xd0]); // total set 2000
        expected.extend_from_slice(&[0x19, 0x0b, 0xb8]); // total go 3000

        assert_eq!(
            hex::encode(&inner),
            hex::encode(&expected),
            "StakeSnapshots golden vector mismatch"
        );
    }

    /// Totals in `StakeSnapshots` are `NonZero Coin` — they must serialise as at
    /// least 1 even if the underlying value was 0. This prevents cardano-cli
    /// from choking on a zeroed out "total" field while the node is still
    /// bootstrapping epoch snapshots.
    #[test]
    fn test_stake_snapshots_zero_totals_encode_as_one() {
        let result = QueryResult::StakeSnapshots(StakeSnapshotsResult {
            pools: vec![],
            total_mark_stake: 0,
            total_set_stake: 0,
            total_go_stake: 0,
        });
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(4));
        assert_eq!(dec.map().unwrap(), Some(0));
        assert_eq!(dec.u64().unwrap(), 1);
        assert_eq!(dec.u64().unwrap(), 1);
        assert_eq!(dec.u64().unwrap(), 1);
    }

    // ─── Stake snapshots (tag 20) — pool IDs must be 28 bytes ───────────────

    #[test]
    fn test_stake_snapshots_pool_id_is_28_bytes() {
        let result = QueryResult::StakeSnapshots(StakeSnapshotsResult {
            pools: vec![PoolStakeSnapshotEntry {
                pool_id: vec![0x9A; 28],
                mark_stake: 100,
                set_stake: 200,
                go_stake: 300,
            }],
            total_mark_stake: 100,
            total_set_stake: 200,
            total_go_stake: 300,
        });
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: array(4) [pool_map, mark_total, set_total, go_total]
        let mut dec = Decoder::new(&inner);
        dec.array().unwrap();
        dec.map().unwrap(); // pool_map(1)
        let pool_id = dec.bytes().unwrap();
        assert_eq!(
            pool_id.len(),
            28,
            "StakeSnapshots pool_id must be 28 bytes, got {}",
            pool_id.len()
        );
    }

    // ─── Default vote (tag 35) — bare word8 encoding ───────────────────────

    #[test]
    fn test_stake_pool_default_vote_bare_word8() {
        let result = QueryResult::StakePoolDefaultVote(1); // DefaultAbstain
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Inner: bare word8 (0=DefaultNo, 1=DefaultAbstain, 2=DefaultNoConfidence)
        let mut dec = Decoder::new(&inner);
        assert_eq!(dec.u8().unwrap(), 1);
    }

    // ─── SPO stake distribution (tag 30) — Map<pool_hash, Coin> ─────────

    #[test]
    fn test_spo_stake_distr_map_encoding() {
        let result = QueryResult::SPOStakeDistr(vec![
            (vec![0x33; 28], 1_000_000),
            (vec![0x44; 28], 2_000_000),
        ]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 2);
        // First entry
        assert_eq!(dec.bytes().unwrap(), &[0x33; 28]);
        assert_eq!(dec.u64().unwrap(), 1_000_000);
        // Second entry
        assert_eq!(dec.bytes().unwrap(), &[0x44; 28]);
        assert_eq!(dec.u64().unwrap(), 2_000_000);
    }

    // ─── DRep delegations (tag 39, V23+) — Map<DRep, Set<Credential>> ───

    /// Helper: decode one Set<Credential> = tag(258) array(n) [array(2) [type, hash(28)], ...].
    fn decode_credential_set(dec: &mut Decoder) -> Vec<(u8, [u8; 28])> {
        let tag = dec.tag().expect("set tag");
        assert_eq!(tag.as_u64(), 258, "credential-set must be tagged 258");
        let n = dec.array().unwrap().unwrap();
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let inner_len = dec.array().unwrap().unwrap();
            assert_eq!(inner_len, 2, "Credential is array(2) [type, hash]");
            let ct = dec.u8().unwrap();
            let h = dec.bytes().unwrap();
            assert_eq!(h.len(), 28, "Credential hash must be 28 bytes");
            out.push((ct, h.try_into().unwrap()));
        }
        out
    }

    /// KeyHash DRep mapped to a single KeyHash staking credential.
    /// Verifies the corrected outer shape `Map<DRep, Set<Credential>>`.
    #[test]
    fn test_drep_delegations_keyhash_drep_with_one_delegator() {
        let result = QueryResult::DRepDelegations(vec![DRepDelegationGroup {
            drep: DRepKey {
                drep_type: 0,
                drep_hash: Some(vec![0xBB; 28]),
            },
            credentials: vec![(0, [0xAA; 28])],
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1, "Expected exactly one map entry");

        // Key: DRep = array(2) [0, hash(28)]
        let drep_len = dec.array().unwrap().unwrap();
        assert_eq!(drep_len, 2);
        assert_eq!(dec.u8().unwrap(), 0, "DRep type should be 0 (KeyHash)");
        let drep_hash = dec.bytes().unwrap();
        assert_eq!(drep_hash.len(), 28, "DRep hash must be 28 bytes");
        assert_eq!(drep_hash, &[0xBB; 28]);

        // Value: Set<Credential>
        let creds = decode_credential_set(&mut dec);
        assert_eq!(creds, [(0, [0xAA; 28])]);
    }

    /// ScriptHash DRep with two delegators (mixed KeyHash / ScriptHash creds).
    #[test]
    fn test_drep_delegations_scripthash_drep_multi_delegators() {
        let result = QueryResult::DRepDelegations(vec![DRepDelegationGroup {
            drep: DRepKey {
                drep_type: 1,
                drep_hash: Some(vec![0x55; 28]),
            },
            credentials: vec![(0, [0x11; 28]), (1, [0x22; 28])],
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();

        let drep_len = dec.array().unwrap().unwrap();
        assert_eq!(drep_len, 2);
        assert_eq!(dec.u8().unwrap(), 1, "DRep type should be 1 (ScriptHash)");
        assert_eq!(dec.bytes().unwrap(), &[0x55; 28]);

        let creds = decode_credential_set(&mut dec);
        assert_eq!(creds.len(), 2);
        // `Credential`'s derived Ord: ScriptHashObj is declared first, so the
        // script credential precedes the key one on the wire.
        assert_eq!(creds[0], (1, [0x22; 28]));
        assert_eq!(creds[1], (0, [0x11; 28]));
    }

    /// AlwaysAbstain (type 2) DRep — `array(1) [2]` key with one delegator.
    #[test]
    fn test_drep_delegations_always_abstain() {
        let result = QueryResult::DRepDelegations(vec![DRepDelegationGroup {
            drep: DRepKey {
                drep_type: 2,
                drep_hash: None,
            },
            credentials: vec![(0, [0xCC; 28])],
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();

        // Key: DRep = array(1) [2]
        let drep_arr_len = dec.array().unwrap().unwrap();
        assert_eq!(
            drep_arr_len, 1,
            "AlwaysAbstain DRep should encode as array(1)"
        );
        assert_eq!(dec.u8().unwrap(), 2, "AlwaysAbstain DRep type should be 2");

        // Value: Set<Credential>
        let creds = decode_credential_set(&mut dec);
        assert_eq!(creds, [(0, [0xCC; 28])]);
    }

    /// AlwaysNoConfidence (type 3) DRep with a ScriptHash delegator.
    #[test]
    fn test_drep_delegations_always_no_confidence() {
        let result = QueryResult::DRepDelegations(vec![DRepDelegationGroup {
            drep: DRepKey {
                drep_type: 3,
                drep_hash: None,
            },
            credentials: vec![(1, [0xDD; 28])],
        }]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.map().unwrap();

        let drep_arr_len = dec.array().unwrap().unwrap();
        assert_eq!(
            drep_arr_len, 1,
            "AlwaysNoConfidence DRep should encode as array(1)"
        );
        assert_eq!(
            dec.u8().unwrap(),
            3,
            "AlwaysNoConfidence DRep type should be 3"
        );

        let creds = decode_credential_set(&mut dec);
        assert_eq!(creds, [(1, [0xDD; 28])]);
    }

    /// Multiple DRep groups covering each variant (KeyHash, ScriptHash,
    /// AlwaysAbstain, AlwaysNoConfidence) plus an empty-credential-set group.
    #[test]
    fn test_drep_delegations_multi_group_all_variants() {
        let result = QueryResult::DRepDelegations(vec![
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type: 0,
                    drep_hash: Some(vec![0x10; 28]),
                },
                credentials: vec![(0, [0x11; 28])],
            },
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type: 1,
                    drep_hash: Some(vec![0x20; 28]),
                },
                credentials: vec![],
            },
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type: 2,
                    drep_hash: None,
                },
                credentials: vec![(0, [0x33; 28]), (1, [0x34; 28])],
            },
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type: 3,
                    drep_hash: None,
                },
                credentials: vec![(0, [0x44; 28])],
            },
        ]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 4, "Four groups should produce map(4)");

        // group 0: KeyHash DRep, 1 cred
        assert_eq!(dec.array().unwrap().unwrap(), 2);
        assert_eq!(dec.u8().unwrap(), 0);
        assert_eq!(dec.bytes().unwrap(), &[0x10; 28]);
        assert_eq!(decode_credential_set(&mut dec).len(), 1);

        // group 1: ScriptHash DRep, empty cred set
        assert_eq!(dec.array().unwrap().unwrap(), 2);
        assert_eq!(dec.u8().unwrap(), 1);
        assert_eq!(dec.bytes().unwrap(), &[0x20; 28]);
        assert!(decode_credential_set(&mut dec).is_empty());

        // group 2: AlwaysAbstain DRep, 2 creds
        assert_eq!(dec.array().unwrap().unwrap(), 1);
        assert_eq!(dec.u8().unwrap(), 2);
        assert_eq!(decode_credential_set(&mut dec).len(), 2);

        // group 3: AlwaysNoConfidence DRep, 1 cred
        assert_eq!(dec.array().unwrap().unwrap(), 1);
        assert_eq!(dec.u8().unwrap(), 3);
        assert_eq!(decode_credential_set(&mut dec).len(), 1);
    }

    /// Empty result encodes as `map(0)`.
    #[test]
    fn test_drep_delegations_empty_is_empty_map() {
        let result = QueryResult::DRepDelegations(vec![]);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 0, "Empty DRepDelegations should encode as map(0)");
    }

    /// Roundtrip: encode → decode → re-encode and ensure byte-equality.
    /// This is a structural roundtrip (we re-build the same `DRepDelegationGroup`
    /// values from the decoded CBOR and compare).
    #[test]
    fn test_drep_delegations_roundtrip() {
        let original = vec![
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type: 0,
                    drep_hash: Some(vec![0x77; 28]),
                },
                credentials: vec![(0, [0x01; 28]), (1, [0x02; 28])],
            },
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type: 2,
                    drep_hash: None,
                },
                credentials: vec![(0, [0x03; 28])],
            },
        ];
        let result = QueryResult::DRepDelegations(original.clone());
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        // Decode back into Vec<DRepDelegationGroup>.
        let mut dec = Decoder::new(&inner);
        let map_len = dec.map().unwrap().unwrap();
        let mut decoded: Vec<DRepDelegationGroup> = Vec::with_capacity(map_len as usize);
        for _ in 0..map_len {
            let arr_len = dec.array().unwrap().unwrap();
            let drep_type = dec.u8().unwrap();
            let drep_hash = if arr_len == 2 {
                Some(dec.bytes().unwrap().to_vec())
            } else {
                None
            };
            let credentials = decode_credential_set(&mut dec);
            decoded.push(DRepDelegationGroup {
                drep: DRepKey {
                    drep_type,
                    drep_hash,
                },
                credentials,
            });
        }
        assert_eq!(decoded.len(), original.len());
        for (a, b) in decoded.iter().zip(original.iter()) {
            assert_eq!(a.drep, b.drep);
            // The set comes back in `Credential`'s ledger order (script first).
            let mut want = b.credentials.clone();
            want.sort_by(cmp_ledger_credential);
            assert_eq!(a.credentials, want);
        }

        // Re-encode and confirm byte-identical CBOR (canonical roundtrip).
        let re_encoded = encode_query_result(&QueryResult::DRepDelegations(decoded));
        assert_eq!(re_encoded, encoded, "roundtrip must be byte-identical");
    }

    // ── N2C protocol wire-format regression tests (Haskell compatibility) ─────
    //
    // These tests verify that Dugite's N2C encoding matches the Haskell
    // cardano-node wire format exactly, so that cardano-cli works against our node.
    //
    // Reference: ouroboros-network/protocols/lib/Ouroboros/Network/Protocol/
    //            LocalStateQuery/Codec.hs and ouroboros-consensus HFC encoding.

    /// MsgResult outer structure: array(2)[4, payload]
    ///
    /// Haskell: `encode (StateQuerying query) (MsgResult result) =
    ///   encodeListLen 2 <> encodeWord 4 <> encodeResult query result`
    #[test]
    fn test_msg_result_outer_tag_is_4() {
        let result = QueryResult::EpochNo(100);
        let encoded = encode_query_result(&result);

        let mut dec = Decoder::new(&encoded);
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 2, "MsgResult must be a 2-element array");

        let tag = dec.u32().unwrap();
        assert_eq!(
            tag, 4,
            "MsgResult tag must be 4 (not 6, which is MsgReAcquire)"
        );
    }

    /// HFC EitherMismatch success wrapper for BlockQuery results: array(1)[result]
    ///
    /// Haskell `encodeEitherMismatch HardForkNodeToClientEnabled (Right a) =
    ///   encodeListLen 1 <> enc a`
    /// Discriminant is array LENGTH (1=success, 2=mismatch), NOT a leading integer tag.
    #[test]
    fn test_hfc_either_mismatch_success_is_array1() {
        // Use a BlockQuery result (needs EitherMismatch wrapping)
        let result = QueryResult::EpochNo(42);
        let encoded = encode_query_result(&result);

        let mut dec = Decoder::new(&encoded);
        dec.array().unwrap(); // outer array(2)
        dec.u32().unwrap(); // tag 4

        // The HFC success wrapper must be array(1), not array(2) with a leading "1" tag
        let wrapper_len = dec.array().unwrap().unwrap();
        assert_eq!(
            wrapper_len, 1,
            "HFC EitherMismatch success wrapper must be array(1), not array(2) with tag"
        );
    }

    /// Top-level queries (SystemStart, ChainBlockNo, ChainPoint) must NOT have the
    /// HFC EitherMismatch wrapper — Haskell encodes them as [4, result] directly.
    #[test]
    fn test_top_level_query_no_hfc_wrapper() {
        let result = QueryResult::SystemStart("2022-04-01T00:00:00Z".to_string());
        let encoded = encode_query_result(&result);

        let mut dec = Decoder::new(&encoded);
        dec.array().unwrap(); // outer array(2)
        dec.u32().unwrap(); // tag 4

        // For SystemStart, the payload must NOT start with array(1) — it starts
        // directly with an array(3) [year, day_of_year, pico_of_day]
        let inner_type = dec.datatype().unwrap();
        assert_eq!(
            inner_type,
            minicbor::data::Type::Array,
            "SystemStart result should be array(3) directly, no HFC wrapper"
        );
        let inner_len = dec.array().unwrap().unwrap();
        assert_eq!(
            inner_len, 3,
            "SystemStart must be array(3)[year, day, pico]"
        );
    }

    /// GetUTxOByAddress: empty UTxO set encodes as [4, [map(0)]]
    ///
    /// Verified against Haskell: empty map = CBOR a0.
    /// Full wire bytes: 82 04 81 a0
    ///   82 = array(2), 04 = MsgResult tag, 81 = array(1), a0 = map(0)
    #[test]
    fn test_utxo_empty_wire_format() {
        let result = QueryResult::UtxoByAddress(vec![], ShelleyBasedEra::Conway);
        let encoded = encode_query_result(&result);

        // Verify exact bytes: 82 04 81 a0
        assert_eq!(
            encoded,
            vec![0x82, 0x04, 0x81, 0xa0],
            "Empty UTxO MsgResult must be exactly [0x82, 0x04, 0x81, 0xa0] = array(2)[4, array(1)[map(0)]]"
        );
    }

    /// GetCurrentEpoch: epoch number 100 encodes as [4, [100]]
    ///
    /// Full wire bytes: 82 04 81 18 64
    ///   82=array(2), 04=tag, 81=array(1), 18 64=uint(100)
    #[test]
    fn test_epoch_no_wire_format() {
        let result = QueryResult::EpochNo(100);
        let encoded = encode_query_result(&result);

        assert_eq!(
            encoded,
            vec![0x82, 0x04, 0x81, 0x18, 0x64],
            "EpochNo(100) MsgResult must be [0x82, 0x04, 0x81, 0x18, 0x64]"
        );
    }

    /// Verify strip_wrappers helper correctly removes [4, []] envelope.
    #[test]
    fn test_strip_wrappers_correctness() {
        // Build [4, [42]] — MsgResult with EpochNo(42) inner value
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap(); // MsgResult tag
        enc.array(1).unwrap(); // HFC success wrapper
        enc.u32(42).unwrap(); // inner value
        let inner = strip_wrappers(&buf);

        let mut dec = Decoder::new(&inner);
        let val = dec.u32().unwrap();
        assert_eq!(
            val, 42,
            "strip_wrappers must correctly expose inner payload"
        );
    }

    /// GetLedgerTip golden vector (issue #407).
    ///
    /// Captured from cardano-node 10.6.2, 43-byte payload:
    ///   82 04 81 82 1a 06884258 5820 344bc3f7b7b3686a181a3c73e4a4050122b888e1b596f2c3a398a6a7fc2c9602
    ///
    /// Structure:
    ///   82 04 — MsgResult [4, ...]
    ///   81    — HFC EitherMismatch success wrapper array(1)
    ///   82    — Point array(2)
    ///   1a 06884258 — slot = 109_576_792
    ///   5820 <32B> — hash bytes
    ///
    /// GetLedgerTip returns a bare Point, NOT a Tip — no block_no in the payload.
    #[test]
    fn test_ledger_tip_wire_format_bare_point() {
        let hash_hex = "344bc3f7b7b3686a181a3c73e4a4050122b888e1b596f2c3a398a6a7fc2c9602";
        let hash: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&hash_hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        let result = QueryResult::LedgerTip {
            slot: 109_576_792,
            hash: hash.clone(),
        };
        let encoded = encode_query_result(&result);

        let mut expected = vec![0x82, 0x04, 0x81, 0x82, 0x1a];
        expected.extend_from_slice(&109_576_792u32.to_be_bytes());
        expected.push(0x58);
        expected.push(0x20);
        expected.extend_from_slice(&hash);

        assert_eq!(
            encoded, expected,
            "GetLedgerTip MsgResult must match the captured cardano-node 10.6.2 bare-Point wire format (issue #407)"
        );
        assert_eq!(encoded.len(), 43, "captured payload length is 43 bytes");
    }

    /// QueryAnytime result (CurrentEra) must NOT be wrapped in HFC EitherMismatch.
    /// Wire format: [4, era_word]
    #[test]
    fn test_current_era_no_hfc_wrapper() {
        let result = QueryResult::CurrentEra(6); // 6 = Conway
        let encoded = encode_query_result(&result);

        let mut dec = Decoder::new(&encoded);
        dec.array().unwrap(); // array(2)
        dec.u32().unwrap(); // tag 4

        // CurrentEra is a bare word (not wrapped in array(1))
        let era = dec.u32().unwrap();
        assert_eq!(
            era, 6,
            "CurrentEra must be a bare word(6) with no HFC wrapper"
        );
    }

    // ── LedgerPeerSnapshot ───────────────────────────────────────────────────

    /// The replies of ouroboros-consensus 5.5.0.0's own golden files
    /// (`ouroboros-consensus-cardano/golden/cardano/QueryVersion3/
    /// CardanoNodeToClientVersion19/Result_Conway_Get{Big,All}LedgerPeerSnapshot` and
    /// `..BigLedgerPeerSnapshotAtOrigin`), with the values of `Examples.hs` L148-187.
    #[test]
    fn ledger_peer_snapshots_are_the_golden_files_of_consensus() {
        use crate::ledger_peers::{BigPool, RelayAccessPoint};
        use crate::node::n2c_query::types::LedgerPeerSnapshotPools::{All, Big};
        use dugite_primitives::{block::Point, hash::Hash32, time::SlotNo};
        let share = num_rational::BigRational::new(9.into(), 10.into());
        let relays = vec![RelayAccessPoint::Address("1.1.1.1:1234".parse().unwrap())];
        let point = Point::Specific(
            SlotNo(42),
            Hash32::from_bytes(*b"<BLOCK HASH, padded to 32 bytes>"),
        );
        let big = Big(vec![BigPool {
            accumulated: share.clone(),
            relative: share.clone(),
            relays: relays.clone(),
        }]);
        for (point, pools, golden) in [
            (
                point.clone(),
                big,
                "818202838301182a58203c424c4f434b20484153482c2070616464656420746f2033322062797465\
                 733e182a9f8382090a82090a9f83011904d29f01010101ffffff",
            ),
            (
                point,
                All(vec![(share, relays)]),
                "818203838301182a58203c424c4f434b20484153482c2070616464656420746f2033322062797465\
                 733e182a9f8282090a9f83011904d29f01010101ffffff",
            ),
            (Point::Origin, Big(vec![]), "818202838100182a9fff"),
        ] {
            let reply = encode_query_result(&QueryResult::LedgerPeerSnapshot {
                point,
                network_magic: 42,
                pools,
            });
            assert_eq!(hex::encode(reply), format!("8204{golden}"));
        }
    }

    /// The relay forms that the golden files do not have. NOT a cardano-node capture: from
    /// `RelayAccessPoint.hs` L245-267, with `IP.fromIPv6` giving eight 16-bit groups.
    #[test]
    fn ledger_relays_encode_as_ledger_relay_access_points() {
        use crate::ledger_peers::RelayAccessPoint;
        for (relay, expected) in [
            (
                RelayAccessPoint::Domain {
                    name: "r.x".into(),
                    port: 3001,
                },
                "8300190bb943722e78",
            ),
            (
                RelayAccessPoint::Address("[2001:db8::1]:3001".parse().unwrap()),
                "8302190bb99f192001190db8000000000001ff",
            ),
            (
                RelayAccessPoint::SrvDomain { name: "r.x".into() },
                "820343722e78",
            ),
        ] {
            let mut buf = Vec::new();
            super::encode_ledger_relay(&mut minicbor::Encoder::new(&mut buf), &relay);
            assert_eq!(hex::encode(buf), expected, "{relay:?}");
        }
    }

    // ─── Issue #434: Conway PParams positional order ────────────────────────
    //
    // Conway PParams encodes as a 31-element positional array where the order
    // is determined by `eraPParams @ConwayEra` in
    // `cardano-ledger/eras/conway/impl/src/Cardano/Ledger/Conway/PParams.hs`.
    // Per current ledger master, `ppGovProtocolVersion` sits at index **12**
    // (right after `tau` and before `ppMinPoolCost`) — NOT at the end.
    //
    // An earlier note in this file claimed protocolVersion was last; that was
    // based on an outdated oracle snapshot and broke `gov-state` decoding in
    // cardano-cli 10.15 against the ConwayEra schema. See issue #434.
    #[test]
    fn test_pparams_conway_positional_order_issue_434() {
        let mut pp = ProtocolParamsSnapshot {
            // Use small distinct sentinel values so a slot mismatch is obvious.
            min_fee_a: 0xA0,
            min_fee_b: 0xA1,
            max_block_body_size: 0xA2,
            max_tx_size: 0xA3,
            max_block_header_size: 0xA4,
            key_deposit: 0xA5,
            pool_deposit: 0xA6,
            e_max: 0xA7,
            n_opt: 0xA8,
            min_pool_cost: 0xC1,
            ada_per_utxo_byte: 0xC2,
            cost_models_v3: Some(vec![100, 200, 300]),
            protocol_version_major: 11,
            protocol_version_minor: 0,
            ..Default::default()
        };
        // Drop V1/V2 to keep the cost-model map deterministic.
        pp.cost_models_v1 = None;
        pp.cost_models_v2 = None;

        let result = QueryResult::ProtocolParams(Box::new(pp), ShelleyBasedEra::Conway);
        let encoded = encode_query_result(&result);
        let payload = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&payload);
        assert_eq!(
            dec.array().unwrap(),
            Some(31),
            "Conway PParams must be a 31-element positional array"
        );

        // [0..=8] flat uints
        assert_eq!(dec.u64().unwrap(), 0xA0); // txFeePerByte
        assert_eq!(dec.u64().unwrap(), 0xA1); // txFeeFixed
        assert_eq!(dec.u64().unwrap(), 0xA2); // maxBBSize
        assert_eq!(dec.u64().unwrap(), 0xA3); // maxTxSize
        assert_eq!(dec.u64().unwrap(), 0xA4); // maxBHSize
        assert_eq!(dec.u64().unwrap(), 0xA5); // keyDeposit
        assert_eq!(dec.u64().unwrap(), 0xA6); // poolDeposit
        assert_eq!(dec.u64().unwrap(), 0xA7); // eMax
        assert_eq!(dec.u64().unwrap(), 0xA8); // nOpt

        // [9..=11] tagged rationals
        for _ in 0..3 {
            let tag = dec.tag().unwrap();
            assert_eq!(tag, minicbor::data::Tag::new(30));
            assert_eq!(dec.array().unwrap(), Some(2));
            let _ = dec.u64().unwrap();
            let _ = dec.u64().unwrap();
        }

        // [12] protocolVersion = array(2)[major, minor] (issue #434)
        assert_eq!(
            dec.array().unwrap(),
            Some(2),
            "index 12 must be protocolVersion as array(2); if this is a uint, protocolVersion is misplaced"
        );
        assert_eq!(dec.u64().unwrap(), 11);
        assert_eq!(dec.u64().unwrap(), 0);

        // [13] minPoolCost
        assert_eq!(dec.u64().unwrap(), 0xC1);
        // [14] coinsPerUTxOByte
        assert_eq!(dec.u64().unwrap(), 0xC2);

        // [15] costModels map
        assert_eq!(dec.map().unwrap(), Some(1));
        assert_eq!(dec.u32().unwrap(), 2); // PlutusV3 = 2
        assert_eq!(dec.array().unwrap(), Some(3));
        for _ in 0..3 {
            let _ = dec.i64().unwrap();
        }

        // [16] prices [tag30, tag30]
        assert_eq!(dec.array().unwrap(), Some(2));
        for _ in 0..2 {
            let _ = dec.tag().unwrap();
            assert_eq!(dec.array().unwrap(), Some(2));
            let _ = dec.u64().unwrap();
            let _ = dec.u64().unwrap();
        }

        // [17] maxTxExUnits [mem, steps]
        assert_eq!(dec.array().unwrap(), Some(2));
        let _ = dec.u64().unwrap();
        let _ = dec.u64().unwrap();

        // [18] maxBlockExUnits [mem, steps]
        assert_eq!(dec.array().unwrap(), Some(2));
        let _ = dec.u64().unwrap();
        let _ = dec.u64().unwrap();

        // [19..=21] flat uints
        let _ = dec.u64().unwrap(); // maxValSize
        let _ = dec.u64().unwrap(); // collateralPct
        let _ = dec.u64().unwrap(); // maxCollateralInputs

        // [22] poolVotingThresholds array(5) of tag30
        assert_eq!(dec.array().unwrap(), Some(5));
        for _ in 0..5 {
            let _ = dec.tag().unwrap();
            assert_eq!(dec.array().unwrap(), Some(2));
            let _ = dec.u64().unwrap();
            let _ = dec.u64().unwrap();
        }

        // [23] drepVotingThresholds array(10) of tag30
        assert_eq!(dec.array().unwrap(), Some(10));
        for _ in 0..10 {
            let _ = dec.tag().unwrap();
            assert_eq!(dec.array().unwrap(), Some(2));
            let _ = dec.u64().unwrap();
            let _ = dec.u64().unwrap();
        }

        // [24..=29] flat uints (committee + gov action + drep)
        for _ in 0..6 {
            let _ = dec.u64().unwrap();
        }

        // [30] minFeeRefScriptCostPerByte (tag30) — last per current ledger master
        let _ = dec.tag().unwrap();
        assert_eq!(dec.array().unwrap(), Some(2));
        let _ = dec.u64().unwrap();
        let _ = dec.u64().unwrap();
    }

    // ─── Reference script (CIP-33) encoding tests ──────────────────────────────

    /// Build a `UtxoSnapshot` with the given `ScriptRef` and no other optional fields,
    /// then encode it via `encode_query_result` and return the inner CBOR map bytes
    /// (key stripped of the MsgResult + HFC wrapper + outer UTxO map header + TxIn key).
    fn encode_utxo_with_script_ref(
        script_ref: Option<dugite_primitives::transaction::ScriptRef>,
    ) -> Vec<u8> {
        let utxo = UtxoSnapshot {
            tx_hash: vec![0xAA; 32],
            output_index: 0,
            address_bytes: vec![0x61u8; 29],
            lovelace: 5_000_000,
            multi_asset: vec![],
            datum_hash: None,
            inline_datum: None,
            script_ref,
        };
        let result = QueryResult::UtxoByAddress(vec![utxo], ShelleyBasedEra::Conway);
        let encoded = encode_query_result(&result);
        // Strip [4, [ map(1) [ [tx_hash, 0] -> output_cbor ] ]]
        // Strip MsgResult + HFC wrapper:
        let inner = strip_wrappers(&encoded);
        // inner = map(1) { [tx_hash, idx] => output }
        let mut dec = Decoder::new(&inner);
        dec.map().unwrap(); // map(1)
        dec.array().unwrap(); // [tx_hash, idx]
        dec.bytes().unwrap(); // tx_hash
        dec.u32().unwrap(); // idx
                            // remaining bytes = output CBOR
        inner[dec.position()..].to_vec()
    }

    /// The output envelope follows Haskell's `EncCBOR (BabbageTxOut era)`
    /// (cardano-ledger f649f975 `Babbage/TxOut.hs:501-506`): `[addr, value]`
    /// with no datum and no script, `[addr, value, datum_hash]` with only a
    /// datum hash, and the map otherwise. An earlier encoder emitted the map
    /// for every output, and copied a stored output's wire bytes verbatim when
    /// it had them.
    #[test]
    fn utxo_output_envelope_is_haskells() {
        let encode =
            |datum_hash: Option<Vec<u8>>,
             inline_datum: Option<Vec<u8>>,
             script_ref: Option<dugite_primitives::transaction::ScriptRef>| {
                let mut buf = Vec::new();
                let mut enc = minicbor::Encoder::new(&mut buf);
                encode_utxo_output(
                    &mut enc,
                    ShelleyBasedEra::Conway,
                    &UtxoSnapshot {
                        tx_hash: vec![0xAA; 32],
                        output_index: 0,
                        address_bytes: vec![0x61u8; 29],
                        lovelace: 5,
                        multi_asset: vec![],
                        datum_hash,
                        inline_datum,
                        script_ref,
                    },
                );
                buf
            };
        let mut addr = vec![0x58, 29];
        addr.extend_from_slice(&[0x61u8; 29]);
        let mut hash = vec![0x58, 32];
        hash.extend_from_slice(&[0xDD; 32]);

        // TxOutCompact: [addr, value].
        let mut want = vec![0x82];
        want.extend_from_slice(&addr);
        want.push(0x05);
        assert_eq!(encode(None, None, None), want);

        // TxOutCompactDH: [addr, value, datum_hash] with the bare hash.
        let mut want = vec![0x83];
        want.extend_from_slice(&addr);
        want.push(0x05);
        want.extend_from_slice(&hash);
        assert_eq!(encode(Some(vec![0xDD; 32]), None, None), want);

        // TxOutCompactDatum: {0: addr, 1: value, 2: [1, #6.24(datum)]}.
        let mut want = vec![0xa3, 0x00];
        want.extend_from_slice(&addr);
        want.extend_from_slice(&[0x01, 0x05, 0x02, 0x82, 0x01, 0xd8, 0x18, 0x41, 0x07]);
        assert_eq!(encode(None, Some(vec![0x07]), None), want);

        // TxOutCompactRefScript with a datum hash: the map, key 2 = [0, hash].
        let native_bytes = vec![0x9f, 0x05, 0x01, 0xff]; // RequireTimeExpire 1, indefinite
        let script_ref = dugite_primitives::transaction::ScriptRef::NativeScript {
            script: dugite_primitives::transaction::NativeScript::InvalidHereafter(
                dugite_primitives::time::SlotNo(1),
            ),
            raw_cbor: Some(native_bytes.clone()),
        };
        let mut want = vec![0xa4, 0x00];
        want.extend_from_slice(&addr);
        want.extend_from_slice(&[0x01, 0x05, 0x02, 0x82, 0x00]);
        want.extend_from_slice(&hash);
        // 3: #6.24(bytes [0, <the script's original bytes>])
        want.extend_from_slice(&[0x03, 0xd8, 0x18, 0x46, 0x82, 0x00]);
        want.extend_from_slice(&native_bytes);
        assert_eq!(encode(Some(vec![0xDD; 32]), None, Some(script_ref)), want);
    }

    /// UTxO output with a PlutusV2 script_ref must encode as map(3) with key 3 =
    /// tag(24) bstr([2, script_bytes]).  This is the most common reference-script
    /// variant on Conway-era Cardano.
    ///
    /// cardano-cli parses this and emits:
    /// ```json
    /// "referenceScript": {
    ///   "script": {"cborHex": "<hex>", "description": "", "type": "PlutusScriptV2"},
    ///   "scriptLanguage": "PlutusScriptLanguage PlutusScriptV2"
    /// }
    /// ```
    #[test]
    fn utxo_output_plutus_v2_script_ref_roundtrip() {
        use dugite_primitives::transaction::ScriptRef;

        // Minimal PlutusV2 script bytes (always-true-v2 inner CBOR from local-devnet)
        let script_bytes = hex::decode("480100002221200101").unwrap();
        let output_cbor =
            encode_utxo_with_script_ref(Some(ScriptRef::PlutusV2(script_bytes.clone())));

        let mut dec = Decoder::new(&output_cbor);
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 3, "Output with PlutusV2 script_ref must be map(3)");

        // key 0: address
        assert_eq!(dec.u32().unwrap(), 0);
        dec.bytes().unwrap();
        // key 1: value
        assert_eq!(dec.u32().unwrap(), 1);
        dec.skip().unwrap();
        // key 3: script_ref = tag(24) bstr(array(2)[2, script_bytes])
        assert_eq!(dec.u32().unwrap(), 3, "Key 3 must be script_ref");
        let tag = dec.tag().unwrap();
        assert_eq!(tag.as_u64(), 24, "script_ref must be wrapped in tag(24)");
        let inner_cbor = dec.bytes().unwrap();
        // inner_cbor = encode_script_ref(PlutusV2) = array(2)[2, bstr(script_bytes)]
        let mut inner_dec = Decoder::new(inner_cbor);
        let arr_len = inner_dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 2, "encode_script_ref must produce array(2)");
        let variant = inner_dec.u32().unwrap();
        assert_eq!(variant, 2, "PlutusV2 variant tag must be 2");
        let decoded_script = inner_dec.bytes().unwrap();
        assert_eq!(
            decoded_script, script_bytes,
            "script bytes must round-trip exactly"
        );
    }

    /// UTxO output with a PlutusV1 script_ref uses variant tag 1.
    #[test]
    fn utxo_output_plutus_v1_script_ref_roundtrip() {
        use dugite_primitives::transaction::ScriptRef;

        let script_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let output_cbor =
            encode_utxo_with_script_ref(Some(ScriptRef::PlutusV1(script_bytes.clone())));

        let mut dec = Decoder::new(&output_cbor);
        assert_eq!(dec.map().unwrap().unwrap(), 3);
        dec.u32().unwrap();
        dec.bytes().unwrap(); // addr
        dec.u32().unwrap();
        dec.skip().unwrap(); // value
        assert_eq!(dec.u32().unwrap(), 3); // key 3
        assert_eq!(dec.tag().unwrap().as_u64(), 24);
        let inner_cbor = dec.bytes().unwrap();
        let mut inner = Decoder::new(inner_cbor);
        inner.array().unwrap();
        assert_eq!(inner.u32().unwrap(), 1, "PlutusV1 variant tag must be 1");
        assert_eq!(inner.bytes().unwrap(), script_bytes);
    }

    /// UTxO output with a PlutusV3 script_ref uses variant tag 3.
    #[test]
    fn utxo_output_plutus_v3_script_ref_roundtrip() {
        use dugite_primitives::transaction::ScriptRef;

        let script_bytes = vec![0x01, 0x02, 0x03];
        let output_cbor =
            encode_utxo_with_script_ref(Some(ScriptRef::PlutusV3(script_bytes.clone())));

        let mut dec = Decoder::new(&output_cbor);
        assert_eq!(dec.map().unwrap().unwrap(), 3);
        dec.u32().unwrap();
        dec.bytes().unwrap();
        dec.u32().unwrap();
        dec.skip().unwrap();
        assert_eq!(dec.u32().unwrap(), 3); // key 3
        assert_eq!(dec.tag().unwrap().as_u64(), 24);
        let inner_cbor = dec.bytes().unwrap();
        let mut inner = Decoder::new(inner_cbor);
        inner.array().unwrap();
        assert_eq!(inner.u32().unwrap(), 3, "PlutusV3 variant tag must be 3");
        assert_eq!(inner.bytes().unwrap(), script_bytes);
    }

    /// UTxO output with a NativeScript reference uses variant tag 0 and encodes
    /// the script as a nested CBOR array, NOT raw bytes.
    ///
    /// cardano-cli parses this and emits:
    /// ```json
    /// "referenceScript": {
    ///   "script": {"cborHex": "<hex>", "description": "", "type": "SimpleScript"},
    ///   "scriptLanguage": "SimpleScriptLanguage"
    /// }
    /// ```
    #[test]
    fn utxo_output_native_script_ref_roundtrip() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{NativeScript, ScriptRef};

        // ScriptPubkey native script
        let key_hash = Hash32::from_bytes([0xCC; 32]);
        let native = NativeScript::ScriptPubkey(key_hash);
        let output_cbor = encode_utxo_with_script_ref(Some(ScriptRef::native(native.clone())));

        let mut dec = Decoder::new(&output_cbor);
        assert_eq!(dec.map().unwrap().unwrap(), 3);
        dec.u32().unwrap();
        dec.bytes().unwrap();
        dec.u32().unwrap();
        dec.skip().unwrap();
        assert_eq!(dec.u32().unwrap(), 3); // key 3
        assert_eq!(dec.tag().unwrap().as_u64(), 24);
        let inner_cbor = dec.bytes().unwrap();
        let mut inner = Decoder::new(inner_cbor);
        // NativeScript variant tag = 0, body = native script encoding
        let arr_len = inner.array().unwrap().unwrap();
        assert_eq!(arr_len, 2, "encode_script_ref must produce array(2)");
        assert_eq!(
            inner.u32().unwrap(),
            0,
            "NativeScript variant tag must be 0"
        );
        // Native ScriptPubkey encodes as array(2)[0, hash28]
        let ns_arr = inner.array().unwrap().unwrap();
        assert_eq!(ns_arr, 2);
        assert_eq!(inner.u32().unwrap(), 0); // ScriptPubkey tag
        let key_bytes = inner.bytes().unwrap();
        // encode_native_script truncates Hash32 to 28 bytes on the wire
        assert_eq!(key_bytes.len(), 28);
        assert_eq!(key_bytes, &[0xCC; 28]);
    }

    /// UTxO output with a datum_hash AND a script_ref must be map(3) with keys
    /// 0 (address), 1 (value), 2 (datum_hash), 3 (script_ref) — the map count
    /// must be 4 in this case.
    #[test]
    fn utxo_output_datum_hash_and_script_ref_is_map_4() {
        use dugite_primitives::transaction::ScriptRef;

        let script_bytes = vec![0x01];
        let utxo = UtxoSnapshot {
            tx_hash: vec![0xBB; 32],
            output_index: 1,
            address_bytes: vec![0x61u8; 29],
            lovelace: 2_000_000,
            multi_asset: vec![],
            datum_hash: Some(vec![0xDD; 32]),
            inline_datum: None,
            script_ref: Some(ScriptRef::PlutusV2(script_bytes)),
        };
        let result = QueryResult::UtxoByAddress(vec![utxo], ShelleyBasedEra::Conway);
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers(&encoded);

        let mut dec = Decoder::new(&inner);
        dec.map().unwrap(); // UTxO map(1)
        dec.array().unwrap();
        dec.bytes().unwrap(); // tx_hash
        dec.u32().unwrap(); // idx
                            // output map
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(
            map_len, 4,
            "Output with datum_hash + script_ref must be map(4)"
        );
        // key order: 0, 1, 2, 3
        let keys: Vec<u32> = (0..4)
            .map(|_| {
                let k = dec.u32().unwrap();
                dec.skip().unwrap();
                k
            })
            .collect();
        assert_eq!(keys, [0, 1, 2, 3], "Keys must appear in order 0,1,2,3");
    }
}

/// Every ledger `Set` in an LSQ reply (one reached through `LC.toEraCBOR`)
/// must carry Haskell `encodeSet`'s bytes at PV >= 9: `tag(258)`, then a
/// definite array up to `lengthThreshold = 23` elements and an indefinite
/// `9f .. ff` array above (cardano-ledger-binary rev 95b369053fd3,
/// `Encoding/Encoder.hs` L442-443, L458-490). The exception is
/// `GetStakePools`, encoded with cardano-binary's plain `toCBOR`: definite at
/// every size.
///
/// Each test drives the REAL reply encoder (`encode_query_result`) and looks
/// for the Set's exact expected bytes, built here byte by byte without the
/// production helpers, at sizes 0, 23, 24 and 300.
#[cfg(test)]
mod set_encoding_threshold_tests {
    use super::{encode_gov_action_state, encode_query_result, encode_relay_cbor};
    use crate::node::n2c_query::types::{
        DRepDelegationGroup, DRepKey, DRepSnapshot, GovActionId, GovStateSnapshot,
        PoolParamsSnapshot, ProposalSnapshot, QueryResult, RelaySnapshot,
    };
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::transaction::{GovAction, Rational};

    const SIZES: [usize; 4] = [0, 23, 24, 300];

    /// Haskell `encodeSet` at PV >= 9, over already-encoded elements.
    fn haskell_set(elems: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![0xd9, 0x01, 0x02]; // tag(258)
        if elems.len() <= 23 {
            out.push(0x80 | elems.len() as u8); // encodeListLen n
        } else {
            out.push(0x9f); // encodeListLenIndef
        }
        for e in elems {
            out.extend_from_slice(e);
        }
        if elems.len() > 23 {
            out.push(0xff); // encodeBreak
        }
        out
    }

    /// The i-th 28-byte hash; ascending in `i`, so already in Set order.
    fn h28(i: usize) -> Vec<u8> {
        let mut h = vec![0x5a; 28];
        h[0] = (i >> 8) as u8;
        h[1] = i as u8;
        h
    }

    fn bstr28(h: &[u8]) -> Vec<u8> {
        let mut v = vec![0x58, 0x1c];
        v.extend_from_slice(h);
        v
    }

    /// `Credential` = `[0, keyhash]`.
    fn key_cred(h: &[u8]) -> Vec<u8> {
        let mut v = vec![0x82, 0x00];
        v.extend(bstr28(h));
        v
    }

    /// The expected Set must appear exactly once in the reply, and the reply
    /// must be one well-formed CBOR item.
    fn assert_set_in_reply(reply: &[u8], expected_set: &[u8], what: &str, n: usize) {
        let hits = reply
            .windows(expected_set.len())
            .filter(|w| *w == expected_set)
            .count();
        assert_eq!(
            hits, 1,
            "{what} with {n} elements: reply does not carry Haskell encodeSet's bytes \
             (header {:#04x})",
            expected_set[3]
        );
        let mut dec = minicbor::Decoder::new(reply);
        dec.skip().expect("reply is well-formed CBOR");
        assert_eq!(dec.position(), reply.len(), "{what}: trailing bytes");
    }

    /// cardano-binary `ToCBOR (Set a)` = `encodeSetSkel`: `encodeSetTag` then
    /// a DEFINITE `encodeListLen size` at every size (cardano-binary
    /// `ToCBOR.hs` L779-808, via `encodeContainerSkel` L758-759). No
    /// threshold, no PV gate.
    fn cardano_binary_set(elems: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![0xd9, 0x01, 0x02]; // encodeSetTag
        let n = elems.len();
        if n <= 23 {
            out.push(0x80 | n as u8);
        } else if n <= 0xff {
            out.extend_from_slice(&[0x98, n as u8]);
        } else {
            out.extend_from_slice(&[0x99, (n >> 8) as u8, n as u8]);
        }
        for e in elems {
            out.extend_from_slice(e);
        }
        out
    }

    /// `GetStakePools` is NOT an `encodeSet` site. ouroboros-consensus
    /// `Shelley/Ledger/Query.hs` `encodeShelleyResult` has
    /// `GetStakePools -> toCBOR` (L930): cardano-binary's `ToCBOR (Set a)`,
    /// which is definite at every size. Every other Set-bearing reply goes
    /// through `LC.toEraCBOR @era` (ledger `EncCBOR`, threshold 23).
    #[test]
    fn get_stake_pools_reply_is_byte_exact_at_the_threshold() {
        for n in SIZES {
            let ids: Vec<Vec<u8>> = (0..n).map(h28).collect();
            let reply = encode_query_result(&QueryResult::StakePools(ids.clone()));
            let elems: Vec<Vec<u8>> = ids.iter().map(|h| bstr28(h)).collect();
            // MsgResult [4, [Set]]: the whole reply, byte for byte.
            let mut expected = vec![0x82, 0x04, 0x81];
            expected.extend(cardano_binary_set(&elems));
            assert_eq!(reply, expected, "GetStakePools with {n} pools");
        }
    }

    #[test]
    fn pool_params_owners_set_is_byte_exact_at_the_threshold() {
        for n in SIZES {
            let owners: Vec<Vec<u8>> = (0..n).map(h28).collect();
            let reply = encode_query_result(&QueryResult::PoolParams(vec![PoolParamsSnapshot {
                pool_id: vec![0x34; 28],
                vrf_keyhash: vec![0u8; 32],
                pledge: 1,
                cost: 2,
                margin_num: 1,
                margin_den: 10,
                reward_account: vec![0xe0; 29],
                owners: owners.clone(),
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            }]));
            let elems: Vec<Vec<u8>> = owners.iter().map(|h| bstr28(h)).collect();
            assert_set_in_reply(&reply, &haskell_set(&elems), "PoolParams owners", n);
        }
    }

    #[test]
    fn drep_delegations_value_set_is_byte_exact_at_the_threshold() {
        for n in SIZES {
            let creds: Vec<(u8, [u8; 28])> =
                (0..n).map(|i| (0u8, h28(i).try_into().unwrap())).collect();
            let reply =
                encode_query_result(&QueryResult::DRepDelegations(vec![DRepDelegationGroup {
                    drep: DRepKey {
                        drep_type: 0,
                        drep_hash: Some(vec![0xbb; 28]),
                    },
                    credentials: creds.clone(),
                }]));
            let elems: Vec<Vec<u8>> = creds.iter().map(|(_, h)| key_cred(h)).collect();
            assert_set_in_reply(&reply, &haskell_set(&elems), "DRepDelegations value", n);
        }
    }

    #[test]
    fn drep_state_delegs_set_is_byte_exact_at_the_threshold() {
        for n in SIZES {
            let delegators: Vec<(u8, [u8; 28])> =
                (0..n).map(|i| (0u8, h28(i).try_into().unwrap())).collect();
            let reply = encode_query_result(&QueryResult::DRepState(vec![DRepSnapshot {
                credential_hash: vec![0x11; 28],
                credential_type: 0,
                deposit: 500_000_000,
                anchor_url: None,
                anchor_hash: None,
                expiry_epoch: 200,
                delegators: delegators.clone(),
            }]));
            let elems: Vec<Vec<u8>> = delegators.iter().map(|(_, h)| key_cred(h)).collect();
            assert_set_in_reply(&reply, &haskell_set(&elems), "DRepState drepDelegs", n);
        }
    }

    fn proposal_with(action: GovAction) -> ProposalSnapshot {
        ProposalSnapshot {
            tx_id: vec![0xaa; 32],
            action_index: 0,
            action_type: "UpdateCommittee".to_string(),
            proposed_epoch: 40,
            expires_epoch: 46,
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            deposit: 100_000_000_000,
            return_addr: vec![0xe0; 29],
            anchor_url: "https://example.invalid/a.json".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: action,
            committee_votes: Vec::new(),
            drep_votes: Vec::new(),
            spo_votes: Vec::new(),
        }
    }

    #[test]
    fn update_committee_members_to_remove_is_byte_exact_at_the_threshold() {
        for n in SIZES {
            let hashes: Vec<Vec<u8>> = (0..n).map(h28).collect();
            let remove: Vec<Credential> = hashes
                .iter()
                .map(|h| Credential::VerificationKey(Hash28::from_bytes(h[..].try_into().unwrap())))
                .collect();
            let action = GovAction::UpdateCommittee {
                prev_action_id: None,
                members_to_remove: remove,
                members_to_add: Default::default(),
                threshold: Rational {
                    numerator: 2,
                    denominator: 3,
                },
            };
            let reply = encode_query_result(&QueryResult::Proposals(vec![proposal_with(action)]));
            let elems: Vec<Vec<u8>> = hashes.iter().map(|h| key_cred(h)).collect();
            assert_set_in_reply(
                &reply,
                &haskell_set(&elems),
                "UpdateCommittee members to remove",
                n,
            );
        }
    }

    #[test]
    fn ratify_state_rs_expired_is_byte_exact_at_the_threshold() {
        for n in SIZES {
            let expired: Vec<GovActionId> = (0..n)
                .map(|i| {
                    let mut tx_id = vec![0x77; 32];
                    tx_id[0] = (i >> 8) as u8;
                    tx_id[1] = i as u8;
                    GovActionId {
                        tx_id,
                        action_index: 0,
                    }
                })
                .collect();
            let reply = encode_query_result(&QueryResult::RatifyState {
                gov: Box::new(GovStateSnapshot::default()),
                enacted: vec![],
                expired: expired.clone(),
                delayed: false,
            });
            // GovActionId = [bstr(32) txId, uint index].
            let elems: Vec<Vec<u8>> = expired
                .iter()
                .map(|g| {
                    let mut v = vec![0x82, 0x58, 0x20];
                    v.extend_from_slice(&g.tx_id);
                    v.push(0x00);
                    v
                })
                .collect();
            assert_set_in_reply(&reply, &haskell_set(&elems), "RatifyState rsExpired", n);
        }
    }

    // ── Seq / list fields: `encodeSeq` = `variableListLenEncoding` ───────────
    //
    // cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs`:
    //   L512-518  encodeSeq f = variableListLenEncoding (Seq.length f) (foldMap' ..)
    //             encodeStrictSeq enc = encodeSeq enc . SSeq.fromStrict
    //   L464-467  variableListLenEncoding: <= lengthThreshold (23) -> exact
    //             length, else encodeListLenIndef <> .. <> encodeBreak
    // and `EncCBOR.hs` L324-328 route `Seq`/`StrictSeq` through them; `OMap`
    // (cardano-data `Data/OMap/Strict.hs` L423-424) is `encodeStrictSeq`.

    /// A Seq (no tag) over already-encoded elements.
    fn haskell_seq(elems: &[Vec<u8>]) -> Vec<u8> {
        let n = elems.len();
        let mut out = Vec::new();
        if n <= 23 {
            out.push(0x80 | n as u8);
        } else {
            out.push(0x9f);
        }
        for e in elems {
            out.extend_from_slice(e);
        }
        if n > 23 {
            out.push(0xff);
        }
        out
    }

    /// The bytes `encode_gov_action_state` writes for the `i`-th proposal.
    fn gas_bytes(p: &ProposalSnapshot) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        encode_gov_action_state(&mut enc, p);
        buf
    }

    fn numbered_proposals(n: usize) -> Vec<ProposalSnapshot> {
        (0..n)
            .map(|i| {
                let mut p = proposal_with(GovAction::InfoAction);
                p.tx_id[0] = (i >> 8) as u8;
                p.tx_id[1] = i as u8;
                p
            })
            .collect()
    }

    /// Elements of the Seq must show up framed exactly once; n = 0 is
    /// excluded because `0x80` is everywhere in a gov-state reply.
    fn assert_seq_in_reply(reply: &[u8], proposals: &[ProposalSnapshot], what: &str) {
        let elems: Vec<Vec<u8>> = proposals.iter().map(gas_bytes).collect();
        let expected = haskell_seq(&elems);
        let n = proposals.len();
        let hits = reply
            .windows(expected.len())
            .filter(|w| *w == &expected[..])
            .count();
        assert_eq!(
            hits, 1,
            "{what} with {n} elements: reply does not carry encodeSeq's bytes (header {:#04x})",
            expected[0]
        );
        let mut dec = minicbor::Decoder::new(reply);
        dec.skip().expect("reply is well-formed CBOR");
        assert_eq!(dec.position(), reply.len(), "{what}: trailing bytes");
    }

    const SEQ_SIZES: [usize; 4] = [1, 23, 24, 300];

    #[test]
    fn get_proposals_reply_is_byte_exact_at_the_threshold() {
        for n in [0usize, 1, 23, 24, 300] {
            let proposals = numbered_proposals(n);
            let reply = encode_query_result(&QueryResult::Proposals(proposals.clone()));
            let elems: Vec<Vec<u8>> = proposals.iter().map(gas_bytes).collect();
            // MsgResult [4, [Seq]]: the whole reply, byte for byte.
            let mut expected = vec![0x82, 0x04, 0x81];
            expected.extend(haskell_seq(&elems));
            assert_eq!(reply, expected, "GetProposals with {n} proposals");
        }
    }

    #[test]
    fn gov_state_proposals_are_byte_exact_at_the_threshold() {
        for n in SEQ_SIZES {
            let proposals = numbered_proposals(n);
            let reply = encode_query_result(&QueryResult::GovState(Box::new(GovStateSnapshot {
                proposals: proposals.clone(),
                ..GovStateSnapshot::default()
            })));
            assert_seq_in_reply(&reply, &proposals, "ConwayGovState proposals (OMap)");
        }
    }

    #[test]
    fn gov_state_ps_proposals_are_byte_exact_at_the_threshold() {
        for n in SEQ_SIZES {
            let proposals = numbered_proposals(n);
            let reply = encode_query_result(&QueryResult::GovState(Box::new(GovStateSnapshot {
                pulser_proposals: proposals.clone(),
                ..GovStateSnapshot::default()
            })));
            assert_seq_in_reply(&reply, &proposals, "PulsingSnapshot psProposals");
        }
    }

    #[test]
    fn ratify_state_rs_enacted_is_byte_exact_at_the_threshold() {
        for n in SEQ_SIZES {
            let proposals = numbered_proposals(n);
            let enacted: Vec<(ProposalSnapshot, GovActionId)> = proposals
                .iter()
                .map(|p| {
                    (
                        p.clone(),
                        GovActionId {
                            tx_id: p.tx_id.clone(),
                            action_index: 0,
                        },
                    )
                })
                .collect();
            let reply = encode_query_result(&QueryResult::RatifyState {
                gov: Box::new(GovStateSnapshot::default()),
                enacted,
                expired: vec![],
                delayed: false,
            });
            assert_seq_in_reply(&reply, &proposals, "RatifyState rsEnacted");
        }
    }

    #[test]
    fn pool_params_relays_are_byte_exact_at_the_threshold() {
        for n in [0usize, 1, 23, 24, 300] {
            let relays: Vec<RelaySnapshot> = (0..n)
                .map(|i| RelaySnapshot::SingleHostName {
                    port: Some(3001),
                    dns_name: format!("relay{i}.example.invalid"),
                })
                .collect();
            let reply = encode_query_result(&QueryResult::PoolParams(vec![PoolParamsSnapshot {
                pool_id: vec![0x34; 28],
                vrf_keyhash: vec![0u8; 32],
                pledge: 1,
                cost: 2,
                margin_num: 1,
                margin_den: 10,
                reward_account: vec![0xe0; 29],
                owners: vec![],
                relays: relays.clone(),
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            }]));
            let elems: Vec<Vec<u8>> = relays
                .iter()
                .map(|r| {
                    let mut buf = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut buf);
                    encode_relay_cbor(&mut enc, r);
                    buf
                })
                .collect();
            let expected = haskell_seq(&elems);
            // Owners (empty set) end with `d9 0102 80`; relays follow, then the
            // null metadata. Anchor on both neighbours so an `n = 0` Seq is
            // not confused with the empty set.
            let mut anchored = vec![0xd9, 0x01, 0x02, 0x80];
            anchored.extend_from_slice(&expected);
            anchored.push(0xf6);
            let hits = reply
                .windows(anchored.len())
                .filter(|w| *w == &anchored[..])
                .count();
            assert_eq!(
                hits, 1,
                "PoolParams relays with {n} entries: not encodeStrictSeq's bytes (header {:#04x})",
                expected[0]
            );
            let mut dec = minicbor::Decoder::new(&reply);
            dec.skip().expect("reply is well-formed CBOR");
            assert_eq!(dec.position(), reply.len());
        }
    }
}

/// Every map an N2C reply writes is a Haskell `Map`: keys ascending in the key
/// type's `Ord`, a definite header up to 23 entries and `bf .. ff` above.
///
/// cardano-ledger-binary rev 95b369053fd3 `Encoding/Encoder.hs` L397-407
/// (`encodeMap`), L430-444 (`variableMapLenEncoding`, `lengthThreshold = 23`);
/// ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L891-929 routes
/// every era-codec reply through `LC.toEraCBOR @era` (the ledger's `EncCBOR`).
/// The `toCBOR` replies (cardano-binary `encodeMapSkel`) are definite at every
/// size and are asserted separately.
///
/// Each test feeds the encoder entries in DESCENDING order with the credential
/// type alternating, so neither the input order nor the numeric wire-tag order
/// (key credentials first) can pass by accident: `Ord Credential` puts script
/// credentials first. The reply is read back as a CBOR tree.
#[cfg(test)]
mod map_encoding_threshold_tests {
    use super::*;
    use crate::node::n2c_query::types::{
        CommitteeMemberSnapshot, CommitteeSnapshot, DRepDelegationGroup, DRepKey, DRepSnapshot,
        DRepStakeEntry, GovActionId, GovStateSnapshot, NextCommitteeData, PoolDistrEntry,
        PoolParamsSnapshot, PoolRewardInfo, PoolStakeSnapshotEntry, ProposalSnapshot, QueryResult,
        StakeAddressSnapshot, StakeDelegDepositEntry, StakePoolSnapshot, StakeSnapshotsResult,
        VoteDelegateeEntry,
    };
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::transaction::{GovAction, Rational};
    use dugite_primitives::value::Lovelace;
    use minicbor::data::Type;
    use minicbor::Decoder;

    const SIZES: [usize; 4] = [1, 23, 24, 100];

    /// The i-th 28-byte hash, ascending in `i`.
    fn h28(i: usize) -> Vec<u8> {
        let mut h = vec![0x5a; 28];
        h[0] = (i >> 8) as u8;
        h[1] = i as u8;
        h
    }

    /// Credential type for the i-th entry: alternates, so both kinds mix.
    fn ctype(i: usize) -> u8 {
        (i % 2) as u8
    }

    /// Indices in DESCENDING order: the reverse of any sorted order.
    fn descending(n: usize) -> impl Iterator<Item = usize> {
        (0..n).rev()
    }

    /// A map read back as a tree: its framing and the raw bytes of its keys.
    struct MapView<'a> {
        indefinite: bool,
        keys: Vec<&'a [u8]>,
    }

    fn read_map<'a>(dec: &mut Decoder<'a>) -> MapView<'a> {
        let input = dec.input();
        let declared = dec.map().expect("a map");
        let mut keys = Vec::new();
        loop {
            match declared {
                Some(n) if keys.len() as u64 == n => break,
                Some(_) => {}
                None => {
                    if dec.datatype().unwrap() == Type::Break {
                        dec.set_position(dec.position() + 1);
                        break;
                    }
                }
            }
            let start = dec.position();
            dec.skip().unwrap();
            keys.push(&input[start..dec.position()]);
            dec.skip().unwrap(); // the value
        }
        MapView {
            indefinite: declared.is_none(),
            keys,
        }
    }

    /// Decode the reply envelope `[4, [result]]` and return a decoder at `result`.
    fn result_of(reply: &[u8]) -> Decoder<'_> {
        let mut dec = Decoder::new(reply);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u32().unwrap(), 4);
        assert_eq!(dec.array().unwrap(), Some(1));
        dec
    }

    /// Assert the `encodeMap` framing rule and strict ascending key order.
    fn assert_map<K: Ord + std::fmt::Debug>(
        view: &MapView<'_>,
        n: usize,
        what: &str,
        ord_key: impl Fn(&[u8]) -> K,
    ) {
        assert_eq!(
            view.indefinite,
            n > 23,
            "{what} with {n} entries: expected a {} header",
            if n > 23 { "indefinite" } else { "definite" }
        );
        assert_ascending(view, n, what, ord_key);
    }

    /// Strict ascending key order under `ord_key`, whatever the framing.
    fn assert_ascending<K: Ord + std::fmt::Debug>(
        view: &MapView<'_>,
        n: usize,
        what: &str,
        ord_key: impl Fn(&[u8]) -> K,
    ) {
        assert_eq!(view.keys.len(), n, "{what}: entry count");
        let keys: Vec<K> = view.keys.iter().map(|k| ord_key(k)).collect();
        for pair in keys.windows(2) {
            assert!(
                pair[0] < pair[1],
                "{what} with {n} entries: keys not strictly ascending: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    fn key_hash_of(raw: &[u8]) -> Vec<u8> {
        Decoder::new(raw).bytes().unwrap().to_vec()
    }

    /// `Ord (Credential kr)`: script (wire tag 1) before key, then the hash.
    fn credential_of(raw: &[u8]) -> (u8, Vec<u8>) {
        let mut d = Decoder::new(raw);
        assert_eq!(d.array().unwrap(), Some(2));
        let tag = d.u8().unwrap();
        (u8::from(tag != 1), d.bytes().unwrap().to_vec())
    }

    /// `Ord DRep`: constructor index, then the hash.
    fn drep_of(raw: &[u8]) -> (u8, Vec<u8>) {
        let mut d = Decoder::new(raw);
        let len = d.array().unwrap().unwrap();
        let tag = d.u8().unwrap();
        (
            tag,
            if len == 2 {
                d.bytes().unwrap().to_vec()
            } else {
                vec![]
            },
        )
    }

    /// `Ord AccountAddress`: network, script before key, hash.
    fn account_of(raw: &[u8]) -> (u8, u8, Vec<u8>) {
        let b = Decoder::new(raw).bytes().unwrap().to_vec();
        (b[0] & 0x0f, u8::from(b[0] & 0x10 == 0), b[1..].to_vec())
    }

    #[test]
    fn stake_deleg_deposits_map_is_ordered_and_framed() {
        for n in SIZES {
            let entries: Vec<_> = descending(n)
                .map(|i| StakeDelegDepositEntry {
                    credential_hash: h28(i).try_into().unwrap(),
                    credential_type: ctype(i),
                    deposit: 2_000_000,
                })
                .collect();
            let reply = encode_query_result(&QueryResult::StakeDelegDeposits(entries));
            let view = read_map(&mut result_of(&reply));
            assert_map(&view, n, "GetStakeDelegDeposits", credential_of);
        }
    }

    #[test]
    fn spo_stake_distr_map_is_ordered_and_framed() {
        for n in SIZES {
            let entries: Vec<_> = descending(n).map(|i| (h28(i), 1_000u64)).collect();
            let reply = encode_query_result(&QueryResult::SPOStakeDistr(entries));
            let view = read_map(&mut result_of(&reply));
            assert_map(&view, n, "GetSPOStakeDistr", key_hash_of);
        }
    }

    fn pool_params(i: usize) -> PoolParamsSnapshot {
        PoolParamsSnapshot {
            pool_id: h28(i),
            vrf_keyhash: vec![0u8; 32],
            pledge: 1,
            cost: 2,
            margin_num: 1,
            margin_den: 10,
            reward_account: vec![0xe0; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        }
    }

    #[test]
    fn stake_pool_params_map_is_ordered_and_framed() {
        for n in SIZES {
            let params: Vec<_> = descending(n).map(pool_params).collect();
            let reply = encode_query_result(&QueryResult::PoolParams(params));
            let view = read_map(&mut result_of(&reply));
            assert_map(&view, n, "GetStakePoolParams", key_hash_of);
        }
    }

    #[test]
    fn pool_state_maps_are_ordered_and_framed() {
        for n in SIZES {
            let reply = encode_query_result(&QueryResult::PoolState {
                pool_params: descending(n).map(pool_params).collect(),
                future_pool_params: descending(n).map(pool_params).collect(),
                retiring: descending(n).map(|i| (h28(i), 7u64)).collect(),
                deposits: descending(n).map(|i| (h28(i), 500_000_000u64)).collect(),
            });
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(4));
            for what in [
                "QueryPoolStateResult stake pool params",
                "QueryPoolStateResult future stake pool params",
                "QueryPoolStateResult retiring",
                "QueryPoolStateResult deposits",
            ] {
                let view = read_map(&mut dec);
                assert_map(&view, n, what, key_hash_of);
            }
        }
    }

    #[test]
    fn stake_address_info_maps_are_ordered_and_framed() {
        for n in SIZES {
            let addrs: Vec<_> = descending(n)
                .map(|i| StakeAddressSnapshot {
                    credential_hash: h28(i).try_into().unwrap(),
                    credential_type: ctype(i),
                    delegated_pool: Some(h28(i).try_into().unwrap()),
                    reward_balance: 5,
                    active_stake: 0,
                })
                .collect();
            let reply = encode_query_result(&QueryResult::StakeAddressInfo(addrs));
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(2));
            let delegations = read_map(&mut dec);
            assert_map(&delegations, n, "delegations", credential_of);
            let rewards = read_map(&mut dec);
            assert_map(&rewards, n, "rewards", credential_of);
        }
    }

    #[test]
    fn stake_snapshots_map_is_ordered_and_framed() {
        for n in SIZES {
            let reply = encode_query_result(&QueryResult::StakeSnapshots(StakeSnapshotsResult {
                pools: descending(n)
                    .map(|i| PoolStakeSnapshotEntry {
                        pool_id: h28(i),
                        mark_stake: 1,
                        set_stake: 2,
                        go_stake: 3,
                    })
                    .collect(),
                total_mark_stake: 1,
                total_set_stake: 2,
                total_go_stake: 3,
            }));
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(4));
            let view = read_map(&mut dec);
            assert_map(&view, n, "StakeSnapshots", key_hash_of);
        }
    }

    #[test]
    fn pool_distr2_and_stake_distribution2_maps_are_ordered_and_framed() {
        for n in SIZES {
            let reply = encode_query_result(&QueryResult::PoolDistr2 {
                pools: descending(n)
                    .map(|i| PoolDistrEntry {
                        pool_id: h28(i),
                        stake: 10,
                        vrf_keyhash: vec![1u8; 32],
                        delegator_count: 1,
                        bls_key: None,
                    })
                    .collect(),
                total_active_stake: 100,
            });
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(2));
            assert_map(&read_map(&mut dec), n, "GetPoolDistr2", key_hash_of);

            let reply = encode_query_result(&QueryResult::StakeDistribution2 {
                pools: descending(n)
                    .map(|i| StakePoolSnapshot {
                        pool_id: h28(i),
                        stake: 10,
                        vrf_keyhash: vec![1u8; 32],
                        total_circulation: 1_000,
                        delegator_count: 1,
                        bls_key: None,
                    })
                    .collect(),
                total_active_stake: 100,
            });
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(2));
            assert_map(&read_map(&mut dec), n, "GetStakeDistribution2", key_hash_of);
        }
    }

    /// DRep of the i-th entry: key hash, script hash, always-abstain, no-confidence.
    fn drep_for(i: usize) -> (u8, Option<Vec<u8>>) {
        match i % 4 {
            0 => (0, Some(h28(i))),
            1 => (1, Some(h28(i))),
            2 => (2, None),
            _ => (3, None),
        }
    }

    #[test]
    fn drep_stake_distr_map_is_ordered_and_framed() {
        for n in SIZES {
            // Only one entry per AlwaysAbstain / AlwaysNoConfidence constructor
            // can exist in a Map, so cap those to a single occurrence each.
            let entries: Vec<_> = descending(n)
                .filter(|i| i % 4 < 2 || *i < 4)
                .map(|i| {
                    let (drep_type, drep_hash) = drep_for(i);
                    DRepStakeEntry {
                        drep_type,
                        drep_hash,
                        stake: 9,
                    }
                })
                .collect();
            let count = entries.len();
            let reply = encode_query_result(&QueryResult::DRepStakeDistr(entries));
            assert_map(
                &read_map(&mut result_of(&reply)),
                count,
                "GetDRepStakeDistr",
                drep_of,
            );
        }
    }

    #[test]
    fn filtered_vote_delegatees_map_is_ordered_and_framed() {
        for n in SIZES {
            let entries: Vec<_> = descending(n)
                .map(|i| VoteDelegateeEntry {
                    credential_hash: h28(i).try_into().unwrap(),
                    credential_type: ctype(i),
                    drep_type: 2,
                    drep_hash: None,
                })
                .collect();
            let reply = encode_query_result(&QueryResult::FilteredVoteDelegatees(entries));
            assert_map(
                &read_map(&mut result_of(&reply)),
                n,
                "GetFilteredVoteDelegatees",
                credential_of,
            );
        }
    }

    #[test]
    fn drep_delegations_map_is_ordered_and_framed() {
        for n in SIZES {
            let groups: Vec<_> = descending(n)
                .filter(|i| i % 4 < 2 || *i < 4)
                .map(|i| {
                    let (drep_type, drep_hash) = drep_for(i);
                    DRepDelegationGroup {
                        drep: DRepKey {
                            drep_type,
                            drep_hash,
                        },
                        credentials: vec![(0, h28(i).try_into().unwrap())],
                    }
                })
                .collect();
            let count = groups.len();
            let reply = encode_query_result(&QueryResult::DRepDelegations(groups));
            assert_map(
                &read_map(&mut result_of(&reply)),
                count,
                "GetDRepDelegations",
                drep_of,
            );
        }
    }

    #[test]
    fn drep_state_map_is_framed() {
        for n in SIZES {
            let dreps: Vec<_> = descending(n)
                .map(|i| DRepSnapshot {
                    credential_hash: h28(i),
                    credential_type: ctype(i),
                    deposit: 500_000_000,
                    anchor_url: None,
                    anchor_hash: None,
                    expiry_epoch: 200,
                    delegators: vec![],
                })
                .collect();
            let reply = encode_query_result(&QueryResult::DRepState(dreps));
            assert_map(
                &read_map(&mut result_of(&reply)),
                n,
                "GetDRepState",
                credential_of,
            );
        }
    }

    fn member(i: usize) -> CommitteeMemberSnapshot {
        CommitteeMemberSnapshot {
            cold_credential: h28(i),
            cold_credential_type: ctype(i),
            hot_status: 1,
            resigned_anchor: None,
            hot_credential: None,
            hot_credential_type: 0,
            member_status: 0,
            expiry_epoch: Some(300),
        }
    }

    #[test]
    fn committee_members_state_merges_live_and_incoming_in_one_ordered_map() {
        for n in SIZES {
            // Live members take the even indices, incoming-only ones the odd,
            // so the merged map interleaves them.
            let live: Vec<_> = descending(2 * n)
                .filter(|i| i % 2 == 0)
                .map(member)
                .collect();
            let next = NextCommitteeData {
                members: (0..2 * n)
                    .filter(|i| i % 2 == 1)
                    .map(|i| ((ctype(i), h28(i)), 400u64))
                    .chain(
                        live.iter()
                            .map(|m| ((m.cold_credential_type, m.cold_credential.clone()), 300u64)),
                    )
                    .collect(),
                threshold: (2, 3),
            };
            let reply = encode_query_result(&QueryResult::CommitteeState(
                CommitteeSnapshot {
                    state_only: vec![],
                    members: live,
                    threshold: Some((2, 3)),
                    current_epoch: 100,
                },
                Some(next),
                Default::default(),
            ));
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(3));
            assert_map(
                &read_map(&mut dec),
                2 * n,
                "GetCommitteeMembersState",
                credential_of,
            );
        }
    }

    #[test]
    fn gov_state_committee_map_is_ordered_and_framed() {
        for n in SIZES {
            let reply = encode_query_result(&QueryResult::GovState(Box::new(GovStateSnapshot {
                committee: CommitteeSnapshot {
                    state_only: vec![],
                    members: descending(n).map(member).collect(),
                    threshold: Some((2, 3)),
                    current_epoch: 100,
                },
                ..GovStateSnapshot::default()
            })));
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(7));
            dec.skip().unwrap(); // [0] Proposals
            assert_eq!(dec.array().unwrap(), Some(1)); // [1] StrictMaybe Just
            assert_eq!(dec.array().unwrap(), Some(2));
            assert_map(&read_map(&mut dec), n, "Committee members", credential_of);
        }
    }

    fn proposal(action: GovAction) -> ProposalSnapshot {
        ProposalSnapshot {
            tx_id: vec![0xaa; 32],
            action_index: 0,
            action_type: "InfoAction".to_string(),
            proposed_epoch: 40,
            expires_epoch: 46,
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            deposit: 100_000_000_000,
            return_addr: vec![0xe0; 29],
            anchor_url: "https://example.invalid/a.json".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: action,
            committee_votes: Vec::new(),
            drep_votes: Vec::new(),
            spo_votes: Vec::new(),
        }
    }

    /// Navigate `GetProposals` reply `[4, [Seq [GovActionState]]]` to the
    /// first `GovActionState` (positioned at its `array(7)`).
    fn first_gov_action_state(reply: &[u8]) -> Decoder<'_> {
        let mut dec = result_of(reply);
        assert_eq!(dec.array().unwrap(), Some(1)); // Seq of one proposal
        assert_eq!(dec.array().unwrap(), Some(7)); // GovActionState
        dec
    }

    #[test]
    fn gov_action_state_vote_maps_are_ordered_and_framed() {
        for n in SIZES {
            let mut p = proposal(GovAction::InfoAction);
            p.committee_votes = descending(n).map(|i| (h28(i), ctype(i), 1u8)).collect();
            p.drep_votes = descending(n).map(|i| (h28(i), ctype(i), 1u8)).collect();
            p.spo_votes = descending(n).map(|i| (h28(i), 1u8)).collect();
            let reply = encode_query_result(&QueryResult::Proposals(vec![p]));
            let mut dec = first_gov_action_state(&reply);
            dec.skip().unwrap(); // [0] gasId
            assert_map(&read_map(&mut dec), n, "gasCommitteeVotes", credential_of);
            assert_map(&read_map(&mut dec), n, "gasDRepVotes", credential_of);
            assert_map(&read_map(&mut dec), n, "gasStakePoolVotes", key_hash_of);
        }
    }

    /// Position a decoder at the `GovAction` of the first proposal: past
    /// `[0..3]` and the `ProposalProcedure`'s deposit and return address.
    fn at_gov_action(reply: &[u8]) -> Decoder<'_> {
        let mut dec = first_gov_action_state(reply);
        for _ in 0..4 {
            dec.skip().unwrap();
        }
        assert_eq!(dec.array().unwrap(), Some(4)); // ProposalProcedure
        dec.skip().unwrap(); // deposit
        dec.skip().unwrap(); // return address
        dec
    }

    #[test]
    fn treasury_withdrawals_map_is_ordered_and_framed() {
        for n in SIZES {
            // Header byte: 0xe0/0xe1 key credential, 0xf0/0xf1 script; the low
            // bit is the network. Mix both so `Ord AccountAddress` is exercised.
            let withdrawals: std::collections::BTreeMap<Vec<u8>, Lovelace> = (0..n)
                .map(|i| {
                    let mut acct = vec![if i.is_multiple_of(2) { 0xe1 } else { 0xf1 }];
                    acct.extend(h28(i));
                    (acct, Lovelace(1))
                })
                .collect();
            let reply = encode_query_result(&QueryResult::Proposals(vec![proposal(
                GovAction::TreasuryWithdrawals {
                    withdrawals,
                    policy_hash: None,
                },
            )]));
            let mut dec = at_gov_action(&reply);
            assert_eq!(dec.array().unwrap(), Some(3));
            assert_eq!(dec.u32().unwrap(), 2);
            assert_map(&read_map(&mut dec), n, "TreasuryWithdrawals", account_of);
        }
    }

    #[test]
    fn update_committee_members_are_ordered_and_framed() {
        for n in SIZES {
            let cred = |i: usize| {
                let h = Hash28::from_bytes(h28(i)[..].try_into().unwrap());
                if i.is_multiple_of(2) {
                    Credential::VerificationKey(h)
                } else {
                    Credential::Script(h)
                }
            };
            let reply = encode_query_result(&QueryResult::Proposals(vec![proposal(
                GovAction::UpdateCommittee {
                    prev_action_id: None,
                    // Descending: the set must be sorted by the encoder.
                    members_to_remove: descending(n).map(cred).collect(),
                    members_to_add: (0..n).map(|i| (cred(i + n), 100u64)).collect(),
                    threshold: Rational {
                        numerator: 2,
                        denominator: 3,
                    },
                },
            )]));
            let mut dec = at_gov_action(&reply);
            assert_eq!(dec.array().unwrap(), Some(5));
            assert_eq!(dec.u32().unwrap(), 4);
            dec.skip().unwrap(); // prev action id
                                 // Set (Credential): tag 258, then definite or indefinite.
            assert_eq!(dec.tag().unwrap().as_u64(), 258);
            let at = dec.position();
            let input = dec.input();
            let indefinite = input[at] == 0x9f;
            assert_eq!(indefinite, n > 23, "members_to_remove with {n} entries");
            let len = dec.array().unwrap();
            let mut keys = Vec::new();
            loop {
                if let Some(l) = len {
                    if keys.len() as u64 == l {
                        break;
                    }
                } else if dec.datatype().unwrap() == Type::Break {
                    dec.set_position(dec.position() + 1);
                    break;
                }
                let start = dec.position();
                dec.skip().unwrap();
                keys.push(credential_of(&input[start..dec.position()]));
            }
            assert_eq!(keys.len(), n);
            assert!(
                keys.windows(2).all(|w| w[0] < w[1]),
                "members_to_remove with {n} entries is not in Ord Credential order"
            );
            assert_map(&read_map(&mut dec), n, "members_to_add", credential_of);
        }
    }

    #[test]
    fn ens_withdrawals_and_next_committee_are_ordered_and_framed() {
        for n in SIZES {
            // One accepted TreasuryWithdrawals action paying `n` accounts, one
            // accepted UpdateCommittee adding `n` members.
            let withdrawals: std::collections::BTreeMap<Vec<u8>, Lovelace> = (0..n)
                .map(|i| {
                    let mut acct = vec![if i.is_multiple_of(2) { 0xe0 } else { 0xf0 }];
                    acct.extend(h28(i));
                    (acct, Lovelace(1))
                })
                .collect();
            let cred = |i: usize| {
                let h = Hash28::from_bytes(h28(i)[..].try_into().unwrap());
                if i.is_multiple_of(2) {
                    Credential::VerificationKey(h)
                } else {
                    Credential::Script(h)
                }
            };
            let treasury = proposal(GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: None,
            });
            let committee = proposal(GovAction::UpdateCommittee {
                prev_action_id: None,
                members_to_remove: vec![],
                members_to_add: (0..n).map(|i| (cred(i), 100u64)).collect(),
                threshold: Rational {
                    numerator: 2,
                    denominator: 3,
                },
            });
            let id = |p: &ProposalSnapshot| GovActionId {
                tx_id: p.tx_id.clone(),
                action_index: p.action_index,
            };
            let reply = encode_query_result(&QueryResult::RatifyState {
                gov: Box::new(GovStateSnapshot::default()),
                enacted: vec![
                    (treasury.clone(), id(&treasury)),
                    (committee.clone(), id(&committee)),
                ],
                expired: vec![],
                delayed: false,
            });
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(4)); // RatifyState
            assert_eq!(dec.array().unwrap(), Some(7)); // EnactState
                                                       // [0] ensCommittee: StrictMaybe (array(2) [Map, threshold])
            assert_eq!(dec.array().unwrap(), Some(1));
            assert_eq!(dec.array().unwrap(), Some(2));
            assert_map(
                &read_map(&mut dec),
                n,
                "ensCommittee members",
                credential_of,
            );
            dec.skip().unwrap(); // threshold
            for _ in 0..4 {
                dec.skip().unwrap(); // constitution, curPParams, prevPParams, treasury
            }
            let ens_withdrawals = read_map(&mut dec);
            assert_map(&ens_withdrawals, n, "ensWithdrawals", credential_of);
        }
    }

    #[test]
    fn reward_info_pools_map_is_ordered_and_framed() {
        for n in SIZES {
            let pools: Vec<_> = descending(n)
                .map(|i| PoolRewardInfo {
                    pool_id: h28(i),
                    stake: 1,
                    owner_pledge: 1,
                    owner_stake: 1,
                    cost: 340_000_000,
                    margin: (1, 10),
                    performance: 1.0,
                })
                .collect();
            let reply =
                encode_query_result(&QueryResult::RewardInfoPools(Default::default(), pools));
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(2), "(RewardParams, Map ..)");
            dec.skip().unwrap(); // RewardParams
            assert_map(&read_map(&mut dec), n, "GetRewardInfoPools", key_hash_of);
        }
    }

    /// `GetNonMyopicMemberRewards -> toCBOR` and the Praos chain-dep state's
    /// `toCBOR praosStateOCertCounters` are cardano-binary maps: DEFINITE at
    /// every size (`encodeMapSkel`), still ascending.
    #[test]
    fn plain_to_cbor_maps_stay_definite_but_ascending() {
        use crate::node::n2c_query::types::NonMyopicRewardEntry;
        for n in [1usize, 24, 100] {
            let rewards: Vec<_> = descending(n)
                .map(|i| NonMyopicRewardEntry {
                    key: crate::node::n2c_query::types::NonMyopicKey::Coin(1_000 + i as u64),
                    pool_rewards: descending(n).map(|j| (h28(j), 5u64)).collect(),
                })
                .collect();
            let reply = encode_query_result(&QueryResult::NonMyopicMemberRewards(rewards));
            let mut dec = result_of(&reply);
            let outer = dec.map().unwrap().expect("definite at every size");
            assert_eq!(outer as usize, n);
            let mut last = None;
            for _ in 0..n {
                assert_eq!(dec.array().unwrap(), Some(2), "Either key");
                assert_eq!(dec.u8().unwrap(), 0, "Left coin");
                let amount = dec.u64().unwrap();
                assert!(last.is_none_or(|l| l < amount), "stake amounts ascend");
                last = Some(amount);
                let inner = read_map(&mut dec);
                assert!(!inner.indefinite, "inner map definite at {n}");
                assert_ascending(&inner, n, "inner pool map", key_hash_of);
            }
        }
    }

    /// `GetRewardInfoPools` is `(RewardParams, Map pool RewardInfoPool)`: `array(2)`, the
    /// 4-field params, and a 6-field record per pool ending in a float64 (cardano-ledger
    /// 95b369053fd3 `Shelley/API/Wallet.hs` L406-433). Written out field by field, since no
    /// golden file carries this query.
    #[test]
    fn reward_info_pools_is_a_pair_of_params_and_six_field_records() {
        use crate::node::n2c_query::types::RewardParamsSnapshot;
        let reply = encode_query_result_payload(&QueryResult::RewardInfoPools(
            RewardParamsSnapshot {
                n_opt: 500,
                a0: (3, 10),
                r_pot: 1_000,
                total_stake: 2_000,
            },
            vec![PoolRewardInfo {
                pool_id: vec![0x11; 28],
                stake: 5,
                owner_pledge: 6,
                owner_stake: 7,
                cost: 8,
                margin: (1, 20),
                performance: 0.885,
            }],
        ));
        let mut expected = Vec::new();
        {
            let mut e = minicbor::Encoder::new(&mut expected);
            e.array(1).unwrap(); // HFC success
            e.array(2).unwrap(); // (RewardParams, Map)
            e.array(4).unwrap();
            e.u16(500).unwrap();
            e.tag(minicbor::data::Tag::new(30)).unwrap();
            e.array(2).unwrap();
            e.u64(3).unwrap();
            e.u64(10).unwrap();
            e.u64(1_000).unwrap();
            e.u64(2_000).unwrap();
            e.map(1).unwrap();
            e.bytes(&[0x11; 28]).unwrap();
            e.array(6).unwrap();
            for v in [5u64, 6, 7, 8] {
                e.u64(v).unwrap();
            }
            e.tag(minicbor::data::Tag::new(30)).unwrap();
            e.array(2).unwrap();
            e.u64(1).unwrap();
            e.u64(20).unwrap();
            e.f64(0.885).unwrap();
        }
        assert_eq!(hex::encode(reply), hex::encode(expected));
    }

    /// `Bound` is array(4) with a trailing `boundNextPerasRound = 0` at the 5.4.0.1 pin
    /// (`HardFork/History/Summary.hs` L573-581), in `GetEraStart` and in every bound of the era
    /// history. Byte-compared with ouroboros-consensus's own goldens
    /// (`golden/cardano/QueryVersion3/CardanoNodeToClientVersion19/Result_AnytimeShelley` and
    /// `Result_HardFork`, tag `release-ouroboros-consensus-5.4.0.1`).
    #[test]
    fn era_bounds_match_the_consensus_goldens() {
        use crate::node::n2c_query::types::{EraBound, EraSummary};
        // Result_AnytimeShelley: `Just (Bound 7_200_000_000_000_000 ps, slot 1000, epoch 10)`.
        let golden_start = hex::decode("81841b0018de76816d80001903e80a00").unwrap();
        let start = QueryResult::EraStart(Some(EraBound {
            next_peras_round: 0,
            slot: 1000,
            epoch: 10,
            time_pico: 0x0018_de76_816d_8000,
        }));
        assert_eq!(
            hex::encode(encode_query_result_payload(&start)),
            hex::encode(&golden_start)
        );

        // Result_HardFork: two eras, every bound array(4).
        let golden = hex::decode(concat!(
            "9f838400000000841b0018de76816d80001903e80a00841864191b5883001481001483841b0018de76",
            "816d80001903e80a00841b0019945ca262000019044c0b008418641907d08300182281001822ff"
        ))
        .unwrap();
        let era =
            |start: (u128, u64, u64), end: (u128, u64, u64), size, len, zone, window| EraSummary {
                start_next_peras_round: 0,
                peras_round_length: None,
                start_time_pico: start.0,
                start_slot: start.1,
                start_epoch: start.2,
                end: Some(EraBound {
                    next_peras_round: 0,
                    time_pico: end.0,
                    slot: end.1,
                    epoch: end.2,
                }),
                epoch_size: size,
                slot_length_ms: len,
                safe_zone: zone,
                genesis_window: window,
            };
        // Build the summaries from the golden's own bytes so the comparison cannot drift from it.
        let mut d = minicbor::Decoder::new(&golden);
        d.array().ok();
        let mut rebuilt = Vec::new();
        let read_bound = |d: &mut minicbor::Decoder<'_>| {
            assert_eq!(
                d.array().unwrap(),
                Some(4),
                "every golden bound is array(4)"
            );
            let time = d.u64().unwrap();
            (
                u128::from(time),
                d.u64().unwrap(),
                d.u64().unwrap(),
                d.u64().unwrap(),
            )
        };
        loop {
            if d.datatype().unwrap() == minicbor::data::Type::Break {
                break;
            }
            assert_eq!(d.array().unwrap(), Some(3));
            let st = read_bound(&mut d);
            let en = read_bound(&mut d);
            assert_eq!(d.array().unwrap(), Some(4));
            let size = d.u64().unwrap();
            let len = d.u64().unwrap();
            assert_eq!(d.array().unwrap(), Some(3));
            assert_eq!(d.u8().unwrap(), 0);
            let zone = d.u64().unwrap();
            d.skip().unwrap();
            let window = d.u64().unwrap();
            rebuilt.push(era(
                (st.0, st.1, st.2),
                (en.0, en.1, en.2),
                size,
                len,
                zone,
                window,
            ));
        }
        assert_eq!(rebuilt.len(), 2);
        assert_eq!(
            hex::encode(encode_query_result_payload(&QueryResult::EraHistory(
                rebuilt
            ))),
            hex::encode(&golden)
        );
    }

    /// The state in a reply of cardano-node 12.0.1, encoded again, gives the bytes of that reply:
    /// in Conway, and in Dijkstra with the field for a Leios announcement.
    #[test]
    fn a_protocol_state_has_the_bytes_of_cardano_node_12() {
        let recorded: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../dugite-cli/tests/fixtures/cardano_node_12/protocol_state.json"
        ))
        .unwrap();
        for (era, fields) in [("conway", 8), ("dijkstra", 9)] {
            let reply = recorded[era].as_str().unwrap();
            let bytes = hex::decode(reply).unwrap();
            let mut d = result_of(&bytes);
            assert_eq!(d.array().unwrap(), Some(fields));
            assert_eq!(d.array().unwrap(), Some(1));
            let last_slot = d.u64().unwrap();
            let ocert_counters: Vec<(Vec<u8>, u64)> = (0..d.map().unwrap().unwrap())
                .map(|_| (d.bytes().unwrap().to_vec(), d.u64().unwrap()))
                .collect();
            assert_eq!(ocert_counters.len(), 2);
            let mut nonce = || {
                assert_eq!((d.array().unwrap(), d.u8().unwrap()), (Some(2), 1));
                d.bytes().unwrap().to_vec()
            };
            let result = QueryResult::DebugChainDepState {
                last_slot,
                last_slot_is_origin: false,
                ocert_counters,
                evolving_nonce: nonce(),
                candidate_nonce: nonce(),
                epoch_nonce: nonce(),
                previous_epoch_nonce: nonce(),
                lab_nonce: nonce(),
                last_epoch_block_nonce: nonce(),
                leios: (era == "dijkstra").then_some(None),
            };
            assert_eq!(hex::encode(encode_query_result(&result)), reply, "{era}");
        }
    }

    #[test]
    fn praos_ocert_counters_stay_definite_but_ascending() {
        for n in [1usize, 24, 100] {
            let reply = encode_query_result(&QueryResult::DebugChainDepState {
                last_slot: 1,
                last_slot_is_origin: false,
                ocert_counters: descending(n).map(|i| (h28(i), 1u64)).collect(),
                evolving_nonce: vec![],
                candidate_nonce: vec![],
                epoch_nonce: vec![],
                previous_epoch_nonce: vec![],
                lab_nonce: vec![],
                last_epoch_block_nonce: vec![],
                leios: None,
            });
            let mut dec = result_of(&reply);
            assert_eq!(dec.array().unwrap(), Some(8)); // PraosState
            dec.skip().unwrap(); // lastSlot
            let view = read_map(&mut dec);
            assert!(!view.indefinite, "toCBOR Map is definite at {n}");
            assert_ascending(&view, n, "praosStateOCertCounters", key_hash_of);
        }
    }

    /// `likelihoodsNM` is a `VMap`: `encodeVMap` = `variableMapLenEncoding`
    /// (`Encoder.hs` L430-444, `EncCBOR.hs` L330-334). Driven through
    /// `DebugEpochState`, the path `query ledger-state` reaches; the expected
    /// bytes are built here without the production writer, and must appear in
    /// the reply exactly once.
    #[test]
    fn non_myopic_likelihoods_switch_to_indefinite_above_23_pools() {
        use crate::node::n2c_query::types::NonMyopicSnapshot;
        for n in SIZES {
            let likelihoods: Vec<(Vec<u8>, Vec<f32>)> =
                descending(n).map(|i| (h28(i), vec![0.0f32, 0.0])).collect();
            // NonMyopic = array(2) [likelihoodsNM, rewardPotNM = 0]
            let mut expected = vec![0x82];
            expected.push(if n <= 23 { 0xa0 | n as u8 } else { 0xbf });
            for i in 0..n {
                expected.extend([0x58, 0x1c]);
                expected.extend(h28(i));
                // indefinite array of two float32 zeros
                expected.extend([0x9f, 0xfa, 0, 0, 0, 0, 0xfa, 0, 0, 0, 0, 0xff]);
            }
            if n > 23 {
                expected.push(0xff);
            }
            expected.push(0x00);
            let reply = encode_query_result(&QueryResult::DebugEpochState {
                ledger_detail: Default::default(),
                treasury: 0,
                reserves: 0,
                snap_mark: Box::default(),
                snap_set: Box::default(),
                snap_go: Box::default(),
                snap_fee: 0,
                gov: Box::default(),
                retiring: vec![],
                dreps: vec![],
                committee: Box::default(),
                gen_delegs: vec![],
                non_myopic: Box::new(NonMyopicSnapshot {
                    likelihoods,
                    reward_pot: 0,
                }),
            });
            let hits = reply
                .windows(expected.len())
                .filter(|w| *w == &expected[..])
                .count();
            assert_eq!(
                hits, 1,
                "likelihoodsNM with {n} pools (header {:#04x})",
                expected[1]
            );
        }
    }

    /// `rsExpired :: Set GovActionId`: ascending by `(TxId, GovActionIx)`.
    #[test]
    fn ratify_state_rs_expired_is_ascending() {
        let id = |b: u8, ix: u32| GovActionId {
            tx_id: vec![b; 32],
            action_index: ix,
        };
        let reply = encode_query_result(&QueryResult::RatifyState {
            gov: Box::new(GovStateSnapshot::default()),
            enacted: vec![],
            expired: vec![id(9, 0), id(2, 5), id(2, 1), id(7, 0)],
            delayed: false,
        });
        let mut dec = result_of(&reply);
        assert_eq!(dec.array().unwrap(), Some(4));
        dec.skip().unwrap(); // EnactState
        dec.skip().unwrap(); // rsEnacted
        assert_eq!(dec.tag().unwrap().as_u64(), 258);
        assert_eq!(dec.array().unwrap(), Some(4));
        let mut got = Vec::new();
        for _ in 0..4 {
            assert_eq!(dec.array().unwrap(), Some(2));
            got.push((dec.bytes().unwrap()[0], dec.u32().unwrap()));
        }
        assert_eq!(got, vec![(2, 1), (2, 5), (7, 0), (9, 0)]);
    }

    #[test]
    fn gen_delegs_map_is_ordered_and_framed() {
        for n in SIZES {
            let delegs: Vec<_> = descending(n)
                .map(|i| (h28(i), h28(i), vec![3u8; 32]))
                .collect();
            let mut buf = Vec::new();
            encode_gen_delegs(&mut minicbor::Encoder::new(&mut buf), &delegs);
            let view = read_map(&mut Decoder::new(&buf));
            assert_map(&view, n, "genDelegs", key_hash_of);
        }
    }

    #[test]
    fn cost_models_map_is_framed() {
        let base = ProtocolParamsSnapshot::default();
        assert!(base.cost_models_v1.is_none() && base.cost_models_v2.is_none());
        // `flattenCostModels` is a `Map Word8 [Int64]` through `encodeMap`: 23
        // languages stay definite, 24 go indefinite.
        for languages in [1usize, 23, 24, 40] {
            let mut pp = base.clone();
            pp.cost_models_unknown = (0..languages)
                .map(|i| (4 + i as u8, vec![1i64, 2, 3]))
                .collect();
            let mut buf = Vec::new();
            encode_protocol_params_cbor(&mut minicbor::Encoder::new(&mut buf), &pp);
            let mut dec = Decoder::new(&buf);
            assert_eq!(dec.array().unwrap(), Some(31));
            for _ in 0..15 {
                dec.skip().unwrap();
            }
            let view = read_map(&mut dec);
            assert_eq!(view.keys.len(), languages);
            assert_eq!(
                view.indefinite,
                languages > 23,
                "costModels, {languages} languages"
            );
        }
    }
}

/// A stake credential is `Credential Staking`, and the TYPE travels with it.
///
/// cardano-ledger 95b369053fd3, `libs/cardano-ledger-core/src/Cardano/Ledger/Credential.hs`:
///
/// ```haskell
/// data Credential (kr :: KeyRole)
///   = ScriptHashObj !ScriptHash
///   | KeyHashObj !(KeyHash kr)
///   deriving (Show, Eq, Generic, Ord)
///
/// instance EncCBOR (Credential kr) where
///   encCBOR = \case
///     KeyHashObj kh -> encodeListLen 2 <> encCBOR (0 :: Word8) <> encCBOR kh
///     ScriptHashObj hs -> encodeListLen 2 <> encCBOR (1 :: Word8) <> encCBOR hs
/// ```
///
/// Every expected reply below is written out byte by byte, not produced by
/// the encoder under test.
#[cfg(test)]
mod credential_type_tests {
    use super::*;
    use crate::node::n2c_query::types::{
        DRepDelegationGroup, DRepKey, DRepSnapshot, StakeAddressSnapshot,
    };

    /// `[tag, bytes(28)]` = `82 tt 58 1c <28 bytes>`.
    fn cred(tag: u8, fill: u8) -> Vec<u8> {
        let mut v = vec![0x82, tag, 0x58, 0x1c];
        v.extend(std::iter::repeat_n(fill, 28));
        v
    }

    /// One DRep (key credential `0x11..`), expiry 200, no anchor, deposit
    /// 500 ADA, and the given `drepDelegs` set bytes.
    fn drep_state_reply(delegs: &[u8]) -> Vec<u8> {
        let mut v = vec![0xa1]; // map(1)
        v.extend(cred(0, 0x11)); // key: KeyHashObj DRep credential
        v.push(0x84); // DRepState = array(4)
        v.extend([0x18, 0xc8]); // drepExpiry = 200
        v.push(0x80); // drepAnchor = SNothing
        v.extend([0x1a, 0x1d, 0xcd, 0x65, 0x00]); // drepDeposit = 500_000_000
        v.extend_from_slice(delegs);
        v
    }

    fn drep(delegators: Vec<(u8, [u8; 28])>) -> QueryResult {
        QueryResult::DRepState(vec![DRepSnapshot {
            credential_hash: vec![0x11; 28],
            credential_type: 0,
            deposit: 500_000_000,
            anchor_url: None,
            anchor_hash: None,
            expiry_epoch: 200,
            delegators,
        }])
    }

    #[test]
    fn drep_state_script_delegator_is_script_hash_obj() {
        let reply = encode_query_result(&drep(vec![(1, [0x22; 28])]));
        let mut delegs = vec![0xd9, 0x01, 0x02, 0x81]; // tag(258) array(1)
        delegs.extend(cred(1, 0x22)); // ScriptHashObj, NOT [0, hash]
        assert_eq!(
            hex::encode(strip_wrappers_for_test(&reply)),
            hex::encode(drep_state_reply(&delegs))
        );
    }

    /// Script credentials first (constructor order), each group by hash. A raw
    /// hash sort interleaves them as 00, 01, 10, ff.
    #[test]
    fn drep_state_mixed_delegators_follow_credential_ord() {
        let reply = encode_query_result(&drep(vec![
            (0, [0x01; 28]),
            (1, [0xff; 28]),
            (0, [0x00; 28]),
            (1, [0x10; 28]),
        ]));
        let mut delegs = vec![0xd9, 0x01, 0x02, 0x84]; // tag(258) array(4)
        delegs.extend(cred(1, 0x10));
        delegs.extend(cred(1, 0xff));
        delegs.extend(cred(0, 0x00));
        delegs.extend(cred(0, 0x01));
        assert_eq!(
            hex::encode(strip_wrappers_for_test(&reply)),
            hex::encode(drep_state_reply(&delegs))
        );
    }

    /// The outer `Map (Credential DRepRole) DRepState` is in the same order:
    /// a script DRep before a key DRep whatever the hashes.
    #[test]
    fn drep_state_map_keys_follow_credential_ord() {
        let one = |t: u8, fill: u8| DRepSnapshot {
            credential_hash: vec![fill; 28],
            credential_type: t,
            deposit: 0,
            anchor_url: None,
            anchor_hash: None,
            expiry_epoch: 0,
            delegators: vec![],
        };
        let reply = encode_query_result(&QueryResult::DRepState(vec![one(0, 0x00), one(1, 0xee)]));
        // value: [0, SNothing, 0, tag(258) []]
        let value = [0x84, 0x00, 0x80, 0x00, 0xd9, 0x01, 0x02, 0x80];
        let mut want = vec![0xa2]; // map(2)
        want.extend(cred(1, 0xee));
        want.extend(value);
        want.extend(cred(0, 0x00));
        want.extend(value);
        assert_eq!(
            hex::encode(strip_wrappers_for_test(&reply)),
            hex::encode(want)
        );
    }

    /// `GetDRepDelegations` carries the same `Set (Credential Staking)`.
    #[test]
    fn drep_delegations_set_follows_credential_ord() {
        let reply = encode_query_result(&QueryResult::DRepDelegations(vec![DRepDelegationGroup {
            drep: DRepKey {
                drep_type: 0,
                drep_hash: Some(vec![0xbb; 28]),
            },
            credentials: vec![(0, [0x01; 28]), (1, [0xf0; 28])],
        }]));
        let mut want = vec![0xa1]; // map(1)
        want.extend(cred(0, 0xbb)); // DRepKeyHash
        want.extend([0xd9, 0x01, 0x02, 0x82]); // tag(258) array(2)
        want.extend(cred(1, 0xf0)); // script first, despite the larger hash
        want.extend(cred(0, 0x01));
        assert_eq!(
            hex::encode(strip_wrappers_for_test(&reply)),
            hex::encode(want)
        );
    }

    /// `GetFilteredDelegationsAndRewardAccounts`: a script stake account is
    /// `[1, hash]` in both maps.
    #[test]
    fn stake_address_info_script_account_is_script_hash_obj() {
        let reply =
            encode_query_result(&QueryResult::StakeAddressInfo(vec![StakeAddressSnapshot {
                credential_hash: [0x88; 28],
                credential_type: 1,
                delegated_pool: Some([0x99; 28]),
                reward_balance: 7,
                active_stake: 0,
            }]));
        let mut want = vec![0x82, 0xa1]; // array(2) [ map(1)
        want.extend(cred(1, 0x88));
        want.extend([0x58, 0x1c]);
        want.extend([0x99; 28]); // pool id
        want.push(0xa1); // map(1)
        want.extend(cred(1, 0x88));
        want.push(0x07); // reward balance
        assert_eq!(
            hex::encode(strip_wrappers_for_test(&reply)),
            hex::encode(want)
        );
    }
}

/// Every `Map`/`Set` keyed by a credential comes out in `Credential`'s LEDGER
/// order (script credentials before key credentials), whatever order the
/// snapshot rows arrive in. cardano-ledger `95b369053fd3`,
/// `Credential.hs:98-101`.
#[cfg(test)]
mod ledger_order_tests {
    use super::*;
    use crate::node::n2c_query::types::*;
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::transaction::Rational;
    use minicbor::Decoder;

    /// The `(type, hash byte)` of each credential key of a map, in wire order.
    fn cred_keys(dec: &mut Decoder<'_>, value_items: usize) -> Vec<(u8, u8)> {
        let n = dec.map().unwrap().unwrap();
        (0..n)
            .map(|_| {
                dec.array().unwrap();
                let t = dec.u8().unwrap();
                let h = dec.bytes().unwrap()[0];
                for _ in 0..value_items {
                    dec.skip().unwrap();
                }
                (t, h)
            })
            .collect()
    }

    // Arrival order mixes key and script credentials, hash-sorted ascending the
    // way a hash-keyed snapshot would present them.
    const ARRIVAL: [(u8, u8); 4] = [(0, 0x01), (1, 0x02), (0, 0x03), (1, 0x04)];
    // Ledger order: scripts first, then keys, each by hash.
    const LEDGER: [(u8, u8); 4] = [(1, 0x02), (1, 0x04), (0, 0x01), (0, 0x03)];

    fn payload(r: &QueryResult) -> Vec<u8> {
        strip_wrappers_for_test(&encode_query_result(r))
    }

    #[test]
    fn stake_deleg_deposits_in_ledger_order() {
        let rows = ARRIVAL
            .iter()
            .map(|&(t, h)| StakeDelegDepositEntry {
                credential_hash: [h; 28],
                credential_type: t,
                deposit: 2_000_000,
            })
            .collect();
        let p = payload(&QueryResult::StakeDelegDeposits(rows));
        assert_eq!(cred_keys(&mut Decoder::new(&p), 1), LEDGER);
    }

    #[test]
    fn stake_address_info_both_maps_in_ledger_order() {
        let rows = ARRIVAL
            .iter()
            .map(|&(t, h)| StakeAddressSnapshot {
                credential_hash: [h; 28],
                credential_type: t,
                delegated_pool: Some([0xaa; 28]),
                reward_balance: 5,
                active_stake: 0,
            })
            .collect();
        let p = payload(&QueryResult::StakeAddressInfo(rows));
        let mut dec = Decoder::new(&p);
        dec.array().unwrap();
        assert_eq!(cred_keys(&mut dec, 1), LEDGER, "delegations map");
        assert_eq!(cred_keys(&mut dec, 1), LEDGER, "rewards map");
    }

    #[test]
    fn filtered_vote_delegatees_in_ledger_order() {
        let rows = ARRIVAL
            .iter()
            .map(|&(t, h)| VoteDelegateeEntry {
                credential_hash: [h; 28],
                credential_type: t,
                drep_type: 2,
                drep_hash: None,
            })
            .collect();
        let p = payload(&QueryResult::FilteredVoteDelegatees(rows));
        assert_eq!(cred_keys(&mut Decoder::new(&p), 1), LEDGER);
    }

    /// `DRep` is the exception: `DRepKeyHash | DRepScriptHash |
    /// DRepAlwaysAbstain | DRepAlwaysNoConfidence` (`DRep.hs:67-72`) is the
    /// numeric tag order, so a key DRep sorts BEFORE a script DRep.
    #[test]
    fn drep_stake_distr_in_drep_order() {
        let e = |t: u8, h: Option<u8>| DRepStakeEntry {
            drep_type: t,
            drep_hash: h.map(|h| vec![h; 28]),
            stake: 1,
        };
        let rows = vec![
            e(3, None),
            e(1, Some(0x01)),
            e(0, Some(0x09)),
            e(2, None),
            e(0, Some(0x02)),
        ];
        let p = payload(&QueryResult::DRepStakeDistr(rows));
        let mut dec = Decoder::new(&p);
        let n = dec.map().unwrap().unwrap();
        let mut got = vec![];
        for _ in 0..n {
            let len = dec.array().unwrap().unwrap();
            let t = dec.u8().unwrap();
            let h = if len == 2 { dec.bytes().unwrap()[0] } else { 0 };
            dec.u64().unwrap();
            got.push((t, h));
        }
        assert_eq!(got, vec![(0, 0x02), (0, 0x09), (1, 0x01), (2, 0), (3, 0)]);
    }

    fn proposal(action: GovAction) -> ProposalSnapshot {
        ProposalSnapshot {
            tx_id: vec![0xaa; 32],
            action_index: 0,
            action_type: "x".to_string(),
            proposed_epoch: 40,
            expires_epoch: 46,
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            deposit: 1,
            return_addr: vec![0xe0; 29],
            anchor_url: "u".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: action,
            committee_votes: ARRIVAL.iter().map(|&(t, h)| (vec![h; 28], t, 1)).collect(),
            drep_votes: ARRIVAL.iter().map(|&(t, h)| (vec![h; 28], t, 0)).collect(),
            spo_votes: vec![(vec![0x09; 28], 1), (vec![0x03; 28], 1)],
        }
    }

    /// `GovActionState`'s two credential-keyed vote maps, its SPO map, and the
    /// embedded `GovAction`'s withdrawals and committee maps/sets.
    #[test]
    fn gov_action_state_maps_in_ledger_order() {
        let acct = |h: u8, f: u8| {
            let mut v = vec![h];
            v.extend_from_slice(&[f; 28]);
            v
        };
        let mut wd = std::collections::BTreeMap::new();
        for a in [acct(0xe1, 1), acct(0xf1, 2), acct(0xe0, 3), acct(0xf0, 4)] {
            wd.insert(a, dugite_primitives::value::Lovelace(1));
        }
        let p = proposal(GovAction::TreasuryWithdrawals {
            withdrawals: wd,
            policy_hash: None,
        });
        let mut buf = Vec::new();
        encode_gov_action_state(&mut minicbor::Encoder::new(&mut buf), &p);
        let mut dec = Decoder::new(&buf);
        dec.array().unwrap();
        dec.skip().unwrap(); // gasId
        assert_eq!(cred_keys(&mut dec, 1), LEDGER, "committee votes");
        assert_eq!(cred_keys(&mut dec, 1), LEDGER, "drep votes");
        let n = dec.map().unwrap().unwrap();
        let spo: Vec<u8> = (0..n)
            .map(|_| {
                let h = dec.bytes().unwrap()[0];
                dec.skip().unwrap();
                h
            })
            .collect();
        assert_eq!(spo, vec![0x03, 0x09]);
        // ProposalProcedure: [deposit, return, gov_action, anchor]
        dec.array().unwrap();
        dec.skip().unwrap();
        dec.skip().unwrap();
        dec.array().unwrap();
        assert_eq!(dec.u32().unwrap(), 2);
        let n = dec.map().unwrap().unwrap();
        let got: Vec<Vec<u8>> = (0..n)
            .map(|_| {
                let k = dec.bytes().unwrap().to_vec();
                dec.skip().unwrap();
                k
            })
            .collect();
        // Network first (testnet 0 before mainnet 1), script before key.
        assert_eq!(
            got,
            vec![acct(0xf0, 4), acct(0xe0, 3), acct(0xf1, 2), acct(0xe1, 1)]
        );
    }

    #[test]
    fn update_committee_action_in_ledger_order() {
        let cr = |t: u8, h: u8| {
            let b = Hash28::from_bytes([h; 28]);
            if t == 1 {
                Credential::Script(b)
            } else {
                Credential::VerificationKey(b)
            }
        };
        let add: std::collections::BTreeMap<Credential, u64> =
            ARRIVAL.iter().map(|&(t, h)| (cr(t, h), 9)).collect();
        let p = proposal(GovAction::UpdateCommittee {
            prev_action_id: None,
            members_to_remove: ARRIVAL.iter().map(|&(t, h)| cr(t, h)).collect(),
            members_to_add: add,
            threshold: Rational {
                numerator: 1,
                denominator: 2,
            },
        });
        let mut buf = Vec::new();
        encode_gov_action_state(&mut minicbor::Encoder::new(&mut buf), &p);
        let mut dec = Decoder::new(&buf);
        dec.array().unwrap();
        for _ in 0..4 {
            dec.skip().unwrap();
        }
        dec.array().unwrap();
        dec.skip().unwrap();
        dec.skip().unwrap();
        dec.array().unwrap();
        assert_eq!(dec.u32().unwrap(), 4);
        dec.skip().unwrap();
        assert_eq!(dec.tag().unwrap().as_u64(), 258);
        let n = dec.array().unwrap().unwrap();
        let removed: Vec<(u8, u8)> = (0..n)
            .map(|_| {
                dec.array().unwrap();
                (dec.u8().unwrap(), dec.bytes().unwrap()[0])
            })
            .collect();
        assert_eq!(removed, LEDGER, "members to remove");
        assert_eq!(cred_keys(&mut dec, 1), LEDGER, "members to add");
    }

    /// One committee map: live and to-be-enacted members interleave by ledger
    /// order, not live-then-new.
    #[test]
    fn committee_state_interleaves_incoming_members_in_ledger_order() {
        let member = |t: u8, h: u8| CommitteeMemberSnapshot {
            cold_credential: vec![h; 28],
            cold_credential_type: t,
            hot_status: 1,
            resigned_anchor: None,
            hot_credential: None,
            hot_credential_type: 0,
            member_status: 0,
            expiry_epoch: Some(500),
        };
        // Live: key 0x01, key 0x03. Incoming: script 0x02, key 0x02.
        let committee = CommitteeSnapshot {
            state_only: vec![],
            members: vec![member(0, 0x01), member(0, 0x03)],
            threshold: Some((2, 3)),
            current_epoch: 100,
        };
        let mut next = NextCommitteeData {
            threshold: (2, 3),
            ..Default::default()
        };
        for (k, e) in [
            ((0u8, vec![0x01; 28]), 500),
            ((0, vec![0x03; 28]), 500),
            ((1, vec![0x02; 28]), 500),
            ((0, vec![0x02; 28]), 500),
        ] {
            next.members.insert(k, e);
        }
        let p = payload(&QueryResult::CommitteeState(
            committee,
            Some(next),
            Default::default(),
        ));
        let mut dec = Decoder::new(&p);
        dec.array().unwrap();
        // Each value is array(4): skip as one item.
        assert_eq!(
            cred_keys(&mut dec, 1),
            vec![(1, 0x02), (0, 0x01), (0, 0x02), (0, 0x03)]
        );
    }
}

/// The `LedgerState` parts of a real cardano-node 11.2.2 `NewEpochState` (a devnet at epoch
/// 4, 20 registered accounts delegating to one pool), re-encoded by this node's own
/// encoders and compared byte for byte.
///
/// The fixture is an oracle reply, not something this node produced: the accounts map, the
/// eleven-field `StakePoolState`, the instant-stake map and the deposit pot are decoded
/// into the structures `build_ledger_state_detail` fills, written back out, and must equal
/// the bytes cardano-node sent.
#[cfg(test)]
mod ledger_state_golden_tests {
    use super::*;
    use crate::node::n2c_query::types::{
        LedgerAccountEntry, LedgerStakePoolState, PoolParamsSnapshot,
    };

    // `include_bytes!` resolves against THIS file, not the crate being built:
    // the fuzz crate compiles this module through `#[path]`, where a
    // `CARGO_MANIFEST_DIR`-relative path would resolve against `fuzz/`.
    const FIXTURE: &[u8] = include_bytes!(
        "../../../../dugite-serialization/tests/fixtures/cardano_node_11_2_2_devnet_epoch4_new_epoch_state.cbor"
    );

    fn range(d: &mut minicbor::Decoder<'_>) -> std::ops::Range<usize> {
        let start = d.position();
        d.skip().unwrap();
        start..d.position()
    }

    struct Slices {
        stake_pools: std::ops::Range<usize>,
        accounts: std::ops::Range<usize>,
        instant_stake: std::ops::Range<usize>,
        deposited: u64,
    }

    fn locate(bytes: &[u8]) -> Slices {
        let mut d = minicbor::Decoder::new(bytes);
        assert_eq!(d.array().unwrap(), Some(7));
        for _ in 0..3 {
            d.skip().unwrap();
        }
        assert_eq!(d.array().unwrap(), Some(4)); // EpochState
        d.skip().unwrap();
        assert_eq!(d.array().unwrap(), Some(2)); // LedgerState
        assert_eq!(d.array().unwrap(), Some(3)); // CertState
        d.skip().unwrap(); // VState
        assert_eq!(d.array().unwrap(), Some(4)); // PState
        d.skip().unwrap(); // psVRFKeyHashes
        let stake_pools = range(&mut d);
        d.skip().unwrap();
        d.skip().unwrap();
        assert_eq!(d.array().unwrap(), Some(4)); // DState
        let accounts = range(&mut d);
        for _ in 0..3 {
            d.skip().unwrap();
        }
        assert_eq!(d.array().unwrap(), Some(6)); // UTxOState
        d.skip().unwrap();
        let deposited = d.u64().unwrap();
        d.skip().unwrap();
        d.skip().unwrap();
        let instant_stake = range(&mut d);
        Slices {
            stake_pools,
            accounts,
            instant_stake,
            deposited,
        }
    }

    fn credential(d: &mut minicbor::Decoder<'_>) -> (u8, [u8; 28]) {
        assert_eq!(d.array().unwrap(), Some(2));
        (d.u8().unwrap(), d.bytes().unwrap().try_into().unwrap())
    }

    fn set_of<T>(
        d: &mut minicbor::Decoder<'_>,
        mut read: impl FnMut(&mut minicbor::Decoder<'_>) -> T,
    ) -> Vec<T> {
        assert_eq!(d.tag().unwrap().as_u64(), 258);
        let n = d.array().unwrap().expect("definite set");
        (0..n).map(|_| read(d)).collect()
    }

    fn decode_accounts(bytes: &[u8]) -> Vec<LedgerAccountEntry> {
        let mut d = minicbor::Decoder::new(bytes);
        let n = d.map().unwrap().unwrap();
        (0..n)
            .map(|_| {
                let (credential_type, credential_hash) = credential(&mut d);
                assert_eq!(d.array().unwrap(), Some(4));
                let balance = d.u64().unwrap();
                let deposit = d.u64().unwrap();
                let pool = if d.datatype().unwrap() == minicbor::data::Type::Null {
                    d.null().unwrap();
                    None
                } else {
                    Some(d.bytes().unwrap().try_into().unwrap())
                };
                assert_eq!(d.datatype().unwrap(), minicbor::data::Type::Null);
                d.null().unwrap();
                LedgerAccountEntry {
                    credential_type,
                    credential_hash,
                    balance,
                    deposit,
                    pool,
                    drep: None,
                }
            })
            .collect()
    }

    fn decode_stake_pools(bytes: &[u8]) -> Vec<LedgerStakePoolState> {
        let mut d = minicbor::Decoder::new(bytes);
        let n = d.map().unwrap().unwrap();
        (0..n)
            .map(|_| {
                let pool_id = d.bytes().unwrap().to_vec();
                assert_eq!(d.array().unwrap(), Some(11), "StakePoolState");
                let vrf_keyhash = d.bytes().unwrap().to_vec();
                assert_eq!(d.array().unwrap(), Some(0), "spsBlsKey");
                let pledge = d.u64().unwrap();
                let cost = d.u64().unwrap();
                assert_eq!(d.tag().unwrap().as_u64(), 30);
                assert_eq!(d.array().unwrap(), Some(2));
                let (margin_num, margin_den) = (d.u64().unwrap(), d.u64().unwrap());
                let (script, account) = credential(&mut d);
                let mut reward_account = vec![if script == 1 { 0xf0 } else { 0xe0 }];
                reward_account.extend(account);
                let owners = set_of(&mut d, |d| d.bytes().unwrap().to_vec());
                assert_eq!(d.array().unwrap(), Some(0), "no relays in the fixture");
                assert_eq!(d.array().unwrap(), Some(0), "no metadata in the fixture");
                let deposit = d.u64().unwrap();
                let delegators = set_of(&mut d, credential);
                LedgerStakePoolState {
                    params: PoolParamsSnapshot {
                        pool_id,
                        vrf_keyhash,
                        pledge,
                        cost,
                        margin_num,
                        margin_den,
                        reward_account,
                        owners,
                        relays: vec![],
                        metadata_url: None,
                        metadata_hash: None,
                        bls_key: None,
                    },
                    deposit,
                    delegators,
                }
            })
            .collect()
    }

    fn decode_instant_stake(bytes: &[u8]) -> Vec<(u8, [u8; 28], u64)> {
        let mut d = minicbor::Decoder::new(bytes);
        let n = d.map().unwrap().unwrap();
        (0..n)
            .map(|_| {
                let (t, h) = credential(&mut d);
                (t, h, d.u64().unwrap())
            })
            .collect()
    }

    fn encoded(f: impl FnOnce(&mut minicbor::Encoder<&mut Vec<u8>>)) -> Vec<u8> {
        let mut buf = Vec::new();
        f(&mut minicbor::Encoder::new(&mut buf));
        buf
    }

    /// `spsMetadata` holds the hash's bytes as registered (`pmHash :: ByteArray`), whatever their
    /// number. The captured pool has none, so the expected bytes put one in its place.
    #[test]
    fn a_stake_pool_states_metadata_hash_is_written_as_registered() {
        let s = locate(FIXTURE);
        let captured = &FIXTURE[s.stake_pools.clone()];
        let mut pools = decode_stake_pools(captured);
        let after = encoded(|e| {
            e.u64(pools[0].deposit).ok();
            encode_credential_set(e, &pools[0].delegators);
        });
        let before = captured
            .strip_suffix(&after[..])
            .and_then(|b| b.strip_suffix(&[0x80]))
            .expect("SNothing, the deposit, the delegators");
        for len in [0usize, 20, 31, 32, 33] {
            let hash = vec![0xab; len];
            pools[0].params.metadata_url = Some("https://p.example".to_string());
            pools[0].params.metadata_hash = Some(hash.clone());
            let metadata = encoded(|e| {
                e.array(1).unwrap().array(2).unwrap();
                e.str("https://p.example").unwrap().bytes(&hash).unwrap();
            });
            assert_eq!(
                hex::encode(encoded(|e| encode_stake_pool_states(e, &pools))),
                hex::encode([before, &metadata, &after].concat()),
                "{len} bytes"
            );
        }
    }

    /// `PoolMetadata` is a URL and a hash. Both encoders write none unless both are there: a URL
    /// alone is not given 32 zero bytes for a hash.
    #[test]
    fn half_of_a_pools_metadata_is_written_as_none() {
        let s = locate(FIXTURE);
        let mut pools = decode_stake_pools(&FIXTURE[s.stake_pools.clone()]);
        let mut written = |url: Option<&str>, hash: Option<Vec<u8>>| {
            pools[0].params.metadata_url = url.map(str::to_string);
            pools[0].params.metadata_hash = hash;
            let params = std::slice::from_ref(&pools[0].params);
            (
                encoded(|e| encode_stake_pool_states(e, &pools)),
                encoded(|e| encode_pool_params_map(e, params)),
            )
        };
        let none = written(None, None);
        assert_eq!(none.1.last(), Some(&0xf6), "null");
        assert_eq!(written(Some("https://p.example"), None), none);
        assert_eq!(written(None, Some(vec![0xab; 32])), none);
        assert_ne!(
            written(Some("https://p.example"), Some(vec![0xab; 32])),
            none
        );
    }

    #[test]
    fn accounts_stake_pools_and_instant_stake_match_cardano_node_byte_for_byte() {
        let bytes = FIXTURE.to_vec();
        let s = locate(&bytes);

        let accounts = decode_accounts(&bytes[s.accounts.clone()]);
        assert_eq!(accounts.len(), 20, "the devnet registered 20 accounts");
        assert_eq!(
            encoded(|e| encode_accounts(e, &accounts)),
            &bytes[s.accounts.clone()],
            "dsAccounts"
        );

        let pools = decode_stake_pools(&bytes[s.stake_pools.clone()]);
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].delegators.len(), 20);
        assert_eq!(
            encoded(|e| encode_stake_pool_states(e, &pools)),
            &bytes[s.stake_pools.clone()],
            "psStakePools"
        );

        let stake = decode_instant_stake(&bytes[s.instant_stake.clone()]);
        assert_eq!(stake.len(), 20);
        assert_eq!(
            encoded(|e| encode_instant_stake(e, &stake)),
            &bytes[s.instant_stake.clone()],
            "utxosInstantStake"
        );

        // `utxosDeposited` is 20 key deposits and one pool deposit.
        let key_deposits: u64 = accounts.iter().map(|a| a.deposit).sum();
        assert_eq!(s.deposited, key_deposits + pools[0].deposit);
    }
}

/// The `Pulsing` arm of `nesRu`, against a capture of a real cardano-node 11.0.1
/// (`tests/fixtures/nesru/pulsing.hex`, taken mid-fold on a devnet: 2 pools, 19 credentials
/// still to fold, 140 registered accounts).
///
/// The capture is decoded into [`PulsingRewardUpdateSnapshot`], written back out by this
/// node's encoder and compared byte for byte. One difference is expected and is the only
/// one allowed: 11.0.1 writes a `StakePoolSnapShot` with ten fields and this node writes
/// the eleven of the pinned ledger (`spssBlsKey`, `array(0)` after the VRF hash), so the
/// capture's `poolPs` is widened before the comparison.
#[cfg(test)]
mod pulsing_golden_tests {
    use super::*;
    use crate::node::n2c_query::types::{
        NonMyopicSnapshot, PoolSnapshotEntry, PossibleRewardUpdateSnapshot, PulsingPoolRewardInfo,
        PulsingRewardUpdateSnapshot, RewardWireEntry,
    };

    // `include_str!` resolves against this file; see the other `FIXTURE`.
    const FIXTURE: &str = include_str!("../../../../../tests/fixtures/nesru/pulsing.hex");

    /// The ledger's typed `Hash32` key: the hash, the credential type, zero padding.
    fn typed(t: u8, h: &[u8]) -> Vec<u8> {
        let mut v = h.to_vec();
        v.push(t);
        v.resize(32, 0);
        v
    }

    fn credential(d: &mut minicbor::Decoder<'_>) -> (u8, [u8; 28]) {
        assert_eq!(d.array().unwrap(), Some(2));
        (d.u8().unwrap(), d.bytes().unwrap().try_into().unwrap())
    }

    fn reward(d: &mut minicbor::Decoder<'_>) -> RewardWireEntry {
        assert_eq!(d.array().unwrap(), Some(3));
        RewardWireEntry {
            is_member: d.u8().unwrap() == 0,
            pool_id: d.bytes().unwrap().to_vec(),
            amount: d.i64().unwrap(),
        }
    }

    fn reward_set(d: &mut minicbor::Decoder<'_>) -> Vec<RewardWireEntry> {
        assert_eq!(d.tag().unwrap().as_u64(), 258);
        let n = d.array().unwrap().unwrap();
        (0..n).map(|_| reward(d)).collect()
    }

    fn map_len(d: &mut minicbor::Decoder<'_>) -> u64 {
        d.map().unwrap().expect("definite map")
    }

    fn rational(d: &mut minicbor::Decoder<'_>) -> (i64, i64) {
        assert_eq!(d.tag().unwrap().as_u64(), 30);
        assert_eq!(d.array().unwrap(), Some(2));
        (d.i64().unwrap(), d.i64().unwrap())
    }

    fn non_myopic(d: &mut minicbor::Decoder<'_>) -> NonMyopicSnapshot {
        assert_eq!(d.array().unwrap(), Some(2));
        let n = map_len(d);
        assert_eq!(n, 0, "the capture's rewNonMyopic has no likelihoods");
        NonMyopicSnapshot {
            likelihoods: vec![],
            reward_pot: d.u64().unwrap(),
        }
    }

    /// `poolPs` of the 11.0.1 capture: ten fields, no `spssBlsKey`.
    fn pool_ps(d: &mut minicbor::Decoder<'_>, pool_id: &[u8]) -> PoolSnapshotEntry {
        assert_eq!(d.array().unwrap(), Some(10));
        let stake = d.u64().unwrap();
        let (ratio_num, ratio_den) = {
            let (n, den) = rational(d);
            (n as u64, den as u128)
        };
        assert_eq!(d.tag().unwrap().as_u64(), 258);
        let n = d.array().unwrap().unwrap();
        let self_delegated_owners = (0..n).map(|_| d.bytes().unwrap().to_vec()).collect();
        let self_delegated_owners_stake = d.u64().unwrap();
        let vrf_keyhash = d.bytes().unwrap().to_vec();
        let pledge = d.u64().unwrap();
        let cost = d.u64().unwrap();
        let (margin_num, margin_den) = {
            let (n, den) = rational(d);
            (n as u64, den as u64)
        };
        let num_delegators = d.u64().unwrap();
        let (t, account_hash28) = credential(d);
        PoolSnapshotEntry {
            pool_id: pool_id.to_vec(),
            stake,
            ratio_num,
            ratio_den,
            self_delegated_owners,
            self_delegated_owners_stake,
            vrf_keyhash,
            pledge,
            cost,
            margin_num,
            margin_den,
            num_delegators,
            account_is_script: t == 1,
            account_hash28: account_hash28.to_vec(),
            bls_key: None,
        }
    }

    fn decode(bytes: &[u8]) -> PulsingRewardUpdateSnapshot {
        let mut d = minicbor::Decoder::new(bytes);
        assert_eq!(d.array().unwrap(), Some(1), "SJust");
        assert_eq!(d.array().unwrap(), Some(3), "Pulsing is array(3)");
        assert_eq!(d.u8().unwrap(), 0, "Pulsing is sum tag 0");
        // RewardSnapShot
        assert_eq!(d.array().unwrap(), Some(8));
        let fees = d.u64().unwrap().into();
        assert_eq!(d.array().unwrap(), Some(2));
        let rew_prot_ver = (d.u64().unwrap(), d.u64().unwrap());
        let rew_non_myopic = non_myopic(&mut d);
        let (delta_r1, r, delta_t1) = (d.u64().unwrap(), d.u64().unwrap(), d.u64().unwrap());
        let likelihoods = (0..map_len(&mut d))
            .map(|_| {
                let pool = d.bytes().unwrap().to_vec();
                let mut w = Vec::new();
                assert_eq!(d.array().unwrap(), None, "a Likelihood is indefinite");
                while d.datatype().unwrap() != minicbor::data::Type::Break {
                    w.push(d.f32().unwrap());
                }
                d.skip().unwrap();
                (pool, w)
            })
            .collect();
        let leaders = (0..map_len(&mut d))
            .map(|_| {
                let (t, h) = credential(&mut d);
                (typed(t, &h), reward_set(&mut d))
            })
            .collect();
        // Pulser
        assert_eq!(d.array().unwrap(), Some(4));
        let pulse_size = d.u64().unwrap();
        assert_eq!(d.array().unwrap(), Some(4), "FreeVars");
        assert_eq!(d.tag().unwrap().as_u64(), 258);
        let mut addrs_rew = Vec::new();
        assert_eq!(
            d.array().unwrap(),
            None,
            "fvAddrsRew is indefinite above 23"
        );
        while d.datatype().unwrap() != minicbor::data::Type::Break {
            addrs_rew.push(credential(&mut d));
        }
        d.skip().unwrap();
        let total_stake = d.i64().unwrap();
        assert_eq!(d.array().unwrap(), Some(2));
        let fv_prot_ver = (d.u64().unwrap(), d.u64().unwrap());
        let pool_reward_info = (0..map_len(&mut d))
            .map(|_| {
                let pool_id = d.bytes().unwrap().to_vec();
                assert_eq!(d.array().unwrap(), Some(5));
                let relative_stake = rational(&mut d);
                let pot = d.i64().unwrap();
                let ps = pool_ps(&mut d, &pool_id);
                let blocks = d.u64().unwrap();
                assert_eq!(d.array().unwrap(), Some(2));
                assert_eq!(d.bytes().unwrap(), &pool_id[..], "LeaderOnlyReward's pool");
                PulsingPoolRewardInfo {
                    pool_id,
                    relative_stake,
                    pot,
                    pool_ps: ps,
                    blocks,
                    leader_amount: d.i64().unwrap(),
                }
            })
            .collect();
        let balance = (0..map_len(&mut d))
            .map(|_| {
                let (t, h) = credential(&mut d);
                assert_eq!(d.array().unwrap(), Some(2));
                (t, h.to_vec(), d.u64().unwrap(), d.bytes().unwrap().to_vec())
            })
            .collect();
        assert_eq!(d.array().unwrap(), Some(2), "RewardAns");
        let accum = (0..map_len(&mut d))
            .map(|_| {
                let (t, h) = credential(&mut d);
                (typed(t, &h), reward(&mut d))
            })
            .collect();
        let recent = (0..map_len(&mut d))
            .map(|_| {
                let (t, h) = credential(&mut d);
                (typed(t, &h), reward_set(&mut d))
            })
            .collect();
        assert_eq!(d.position(), bytes.len(), "the whole capture was read");
        PulsingRewardUpdateSnapshot {
            fees,
            rew_prot_ver,
            rew_non_myopic,
            delta_r1,
            r,
            delta_t1,
            likelihoods,
            leaders,
            pulse_size,
            addrs_rew,
            total_stake,
            fv_prot_ver,
            pool_reward_info,
            balance,
            accum,
            recent,
            min_pool_cost: 0,
            min_pool_margin: (0, 1),
        }
    }

    /// The capture as cardano-node 12.0.1 writes it: `FreeVars` with `fvMinPoolCost` and
    /// `fvMinPoolMargin`, which are 0 here, and each `poolPs` with eleven fields, not ten.
    fn widened(bytes: &[u8]) -> Vec<u8> {
        // `poolPs` is `8a <stake> <ratio> <owners> <ownersStake> 58 20 <vrf 32> ..`; find
        // each by walking the capture's pool map the way `decode` does.
        let mut d = minicbor::Decoder::new(bytes);
        d.array().unwrap();
        d.array().unwrap();
        d.u8().unwrap();
        d.skip().unwrap(); // RewardSnapShot
        d.array().unwrap(); // Pulser
        d.skip().unwrap(); // pulse size
        let free_vars = d.position();
        assert_eq!(d.array().unwrap(), Some(4)); // FreeVars
        d.skip().unwrap(); // fvAddrsRew
        d.skip().unwrap(); // fvTotalStake
        d.skip().unwrap(); // fvProtVer
        let mut copied = d.position();
        let mut out = bytes[..copied].to_vec();
        out[free_vars] = 0x86;
        out.extend_from_slice(&[0x00, 0xd8, 0x1e, 0x82, 0x00, 0x01]);
        for _ in 0..map_len(&mut d) {
            d.skip().unwrap(); // pool id
            d.array().unwrap();
            d.skip().unwrap(); // relative stake
            d.skip().unwrap(); // pot
            let start = d.position();
            assert_eq!(d.array().unwrap(), Some(10));
            for _ in 0..4 {
                d.skip().unwrap(); // stake, ratio, owners, ownersStake
            }
            d.skip().unwrap(); // vrf
            let after_vrf = d.position();
            out.extend_from_slice(&bytes[copied..start]);
            out.push(0x8b); // array(11)
            out.extend_from_slice(&bytes[start + 1..after_vrf]);
            out.push(0x80); // spssBlsKey = SNothing
            copied = after_vrf;
            for _ in 0..6 {
                d.skip().unwrap();
            }
            d.skip().unwrap(); // blocks
            d.skip().unwrap(); // leader reward
        }
        out.extend_from_slice(&bytes[copied..]);
        out
    }

    fn fixture() -> Vec<u8> {
        hex::decode(FIXTURE.trim()).unwrap()
    }

    #[test]
    fn pulsing_arm_matches_cardano_node_byte_for_byte() {
        let bytes = fixture();
        let model = decode(&bytes);
        // Guard against a vacuous pass: the capture really is mid-fold.
        assert_eq!(model.pool_reward_info.len(), 1);
        assert_eq!(model.likelihoods.len(), 2);
        assert_eq!(model.balance.len(), 19);
        assert_eq!(model.addrs_rew.len(), 140);
        assert_eq!(model.accum.len(), 1);
        assert_eq!(model.recent.len(), 1);
        assert_eq!(model.pulse_size, 1);

        let mut buf = Vec::new();
        encode_possible_reward_update(
            &mut minicbor::Encoder::new(&mut buf),
            &PossibleRewardUpdateSnapshot::Pulsing(Box::new(model)),
        );
        assert_eq!(hex::encode(&buf), hex::encode(widened(&bytes)));
    }

    /// `FreeVars` of cardano-node 12.0.1: `fvMinPoolCost` and `fvMinPoolMargin` after the
    /// protocol version (`Shelley/RewardUpdate.hs`).
    #[test]
    fn the_free_variables_have_the_least_cost_and_margin() {
        let encode = |min_pool_cost, min_pool_margin| {
            let mut buf = Vec::new();
            let model = PulsingRewardUpdateSnapshot {
                fv_prot_ver: (12, 0),
                min_pool_cost,
                min_pool_margin,
                ..Default::default()
            };
            encode_pulsing_reward_update(&mut minicbor::Encoder::new(&mut buf), &model);
            hex::encode(buf)
        };
        // [addrs, total stake, version, cost, margin, pools]
        let head = "86d901028000820c00";
        assert!(encode(0, (0, 1)).contains(&format!("{head}00d81e820001")));
        let dijkstra = encode(170_000_000, (2, 100));
        assert!(dijkstra.contains(&format!("{head}1a0a21fe80d81e82011832")));
    }
}

/// What cardano-node 12.0.1 writes of a Dijkstra ledger. The bytes are written
/// out from the `EncCBOR` instances; whole replies are compared by `check-haskell-states
/// --replies` with those of a node on preview, whose pools had no active key yet.
#[cfg(test)]
mod dijkstra_reply_tests {
    use super::*;
    use crate::node::n2c_query::types::{
        LedgerStakePoolState, LedgerStateDetail, LeiosSnapshotPart, PoolDistrEntry,
        PoolParamsSnapshot, QueriedStakePoolState, StakePoolSnapshot,
    };
    use dugite_primitives::block::EbReferencesAnnouncement;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::time::{EpochNo, SlotNo};
    use dugite_primitives::transaction::PoolBlsKey;
    use dugite_primitives::value::Lovelace;

    fn bytes(write: impl FnOnce(&mut minicbor::Encoder<&mut Vec<u8>>)) -> String {
        let mut buf = Vec::new();
        write(&mut minicbor::Encoder::new(&mut buf));
        hex::encode(buf)
    }

    /// `StrictMaybe BlsKeyState` of the key `4b..` from epoch 9.
    fn active() -> (Option<RegisteredBlsKey>, String) {
        let key = RegisteredBlsKey::Active {
            public_key: vec![0x4b; 192],
            registered_in: EpochNo(9),
        };
        (Some(key), format!("818258c0{}09", "4b".repeat(192)))
    }

    fn announcement() -> EbAnnouncement {
        EbAnnouncement {
            announcement: EbReferencesAnnouncement {
                hash: Hash32::from_bytes([0xeb; 32]),
                size: 20,
            },
            issuer: Hash28::from_bytes([0x15; 28]),
            slot: SlotNo(7),
            header_hash: Hash32::from_bytes([0x4e; 32]),
            is_applied: true,
        }
    }

    fn seat(pool: u8, key: Option<u8>) -> LeiosSeat {
        LeiosSeat {
            pool: Hash28::from_bytes([pool; 28]),
            stake: Lovelace(2),
            total_active_stake: 6,
            public_key: key.map(|k| vec![k; 192]),
        }
    }

    /// Future parameters have the key with its proof after the VRF key hash, active ones none.
    #[test]
    fn pool_parameters_have_a_key_only_before_the_epoch_boundary() {
        let entry = |bls_key| {
            bytes(|enc| {
                encode_pool_params_entry(
                    enc,
                    &PoolParamsSnapshot {
                        pool_id: vec![1; 28],
                        vrf_keyhash: vec![2; 32],
                        margin_den: 1,
                        reward_account: vec![3; 29],
                        bls_key,
                        ..Default::default()
                    },
                )
            })
        };
        let id = "01".repeat(28);
        let vrf = "02".repeat(32);
        let head = |n: &str| format!("581c{id}{n}581c{id}5820{vrf}");
        let without = entry(None);
        assert!(without.starts_with(&head("89")), "{without}");
        assert_eq!(entry(active().0), without);
        let with = entry(Some(RegisteredBlsKey::Future(PoolBlsKey {
            public_key: vec![0x4b; 192],
            possession_proof: vec![0x9f; 96],
        })));
        let key = format!("8258c0{}5860{}", "4b".repeat(192), "9f".repeat(96));
        let rest = without.strip_prefix(&head("89")).unwrap();
        assert_eq!(with, format!("{}{key}{rest}", head("8a")));
    }

    #[test]
    fn a_stake_distribution_has_the_active_key() {
        let (key, key_bytes) = active();
        let entry = |bls_key| StakePoolSnapshot {
            pool_id: vec![1; 28],
            stake: 1,
            vrf_keyhash: vec![2; 32],
            total_circulation: 2,
            delegator_count: 1,
            bls_key,
        };
        let one = |n: &str, key: &str| {
            let (id, vrf) = ("01".repeat(28), "02".repeat(32));
            format!("82a1581c{id}{n}d81e820102015820{vrf}{key}02")
        };
        let distribution = |key| bytes(|enc| encode_stake_distribution2(enc, &[entry(key)], 2));
        // `IndividualPoolStake`: the place is there only for a key.
        assert_eq!(distribution(None), one("83", ""));
        assert_eq!(distribution(key.clone()), one("84", &key_bytes));

        // `QueryResultIndividualPoolStake`: from version 12 on it is always there.
        let queried = |bls_key| {
            let entry = PoolDistrEntry {
                pool_id: vec![1; 28],
                stake: 1,
                vrf_keyhash: vec![2; 32],
                delegator_count: 1,
                bls_key,
            };
            bytes(|enc| encode_pool_distr2(enc, &[entry], 2))
        };
        assert_eq!(queried(None), one("83", ""));
        assert_eq!(queried(Some(None)), one("84", "80"));
        assert_eq!(queried(Some(key)), one("84", &key_bytes));
    }

    #[test]
    fn the_snapshots_have_the_committee_and_the_age_of_keys() {
        let empty = SnapshotStakeData {
            epoch: 3,
            ..Default::default()
        };
        let with = SnapshotStakeData {
            epoch: 3,
            leios: LeiosSnapshotPart {
                committee_size: 600,
                max_key_age: 95,
                committee: vec![seat(1, Some(0x4b)), seat(2, None)],
            },
            ..Default::default()
        };
        let snap = bytes(|enc| encode_snap_shot(enc, &empty));
        let of = |s: &SnapshotStakeData| bytes(|enc| encode_snapshots(enc, s, s, s, 4));
        assert_eq!(of(&empty), format!("8484{snap}03000082{snap}8081{snap}04"));
        // [snap, epoch, 600, 95], [snap, [[1/3, [key]], [1/3, []]]], [snap], fee
        let seats = format!("8282d81e8201038158c0{}82d81e82010380", "4b".repeat(192));
        assert_eq!(
            of(&with),
            format!("8484{snap}03190258185f82{snap}{seats}81{snap}04")
        );
    }

    /// The committee in a snapshot is a list: indefinite above 23 seats. The one in the reply to
    /// the query of its own is a vector: definite, whatever its size.
    #[test]
    fn a_committee_of_more_than_23_seats_is_an_indefinite_list_in_a_snapshot() {
        for (n, in_snapshot, in_reply) in [(23, "97", "97"), (24, "9f", "9818")] {
            let seats = vec![seat(2, None); n];
            let one = "82d81e82010380";
            let end = if n > 23 { "ff" } else { "" };
            assert_eq!(
                bytes(|enc| encode_leios_seats(enc, &seats)),
                format!("{in_snapshot}{}{end}", one.repeat(n))
            );
            let one = format!("83d81e82010380581c{}", "02".repeat(28));
            assert_eq!(
                bytes(|enc| encode_leios_committee(enc, &seats, &[])),
                format!("82{in_reply}{}8180", one.repeat(n))
            );
        }
    }

    #[test]
    fn the_committee_reply_names_the_pools() {
        let reply =
            bytes(|enc| encode_leios_committee(enc, &[], &[seat(1, Some(0x4b)), seat(2, None)]));
        let key = "4b".repeat(192);
        let (one, two) = ("01".repeat(28), "02".repeat(28));
        assert_eq!(
            reply,
            format!("8280818283d81e8201038158c0{key}581c{one}83d81e82010380581c{two}")
        );
    }

    /// The replies of cardano-node 12.0.1 to `GetStakePoolState` on a Conway devnet of two pools,
    /// with the delegators and without.
    const TWO_POOLS: &str =
        "581c7fd9b11be6163f5ffa473be52a79fb97a8a26b33a26bb94f5ce913f48e5820d9615ae754\
             0930716fa3407be211ea458e3d6069b19e7999772975d252ebda33f60000d81e820001820058\
             1c19d869836b0f5e4cd567afb5d1d55cc9dda621262f5868e18e2a0275d901028080f60001d9\
             0102818200581c60fd20bac73ff363371ba9d997cf321d5e4801703932fd696e898571f6f658\
             1ceb4056f0e57d08bd736821f67cd5f0bb4060f9a41bb21a0040e458178e5820279089c80f39\
             4a5ee9cf30b6756404197cf9d25479565e0835985a31f44ea200f60000d81e8200018200581c\
             ad479f8ba8af974f04ded7224d8175b0b2dc729ffd32edfeee8d6186d901028080f60002d901\
             02828200581cd20086fadc72bf4b5abed8b960bce675ecaa0c04c7f3c26a4fd9a2948200581c\
             e946de6b634d496fc310580abe31bd330a62bde7550a4cb547362f07f6f6";
    const TWO_POOLS_WITHOUT_DELEGATORS: &str =
        "581c7fd9b11be6163f5ffa473be52a79fb97a8a26b33a26bb94f5ce913f48e5820d9615ae754\
             0930716fa3407be211ea458e3d6069b19e7999772975d252ebda33f60000d81e820001820058\
             1c19d869836b0f5e4cd567afb5d1d55cc9dda621262f5868e18e2a0275d901028080f60001f6\
             f6f6581ceb4056f0e57d08bd736821f67cd5f0bb4060f9a41bb21a0040e458178e5820279089\
             c80f394a5ee9cf30b6756404197cf9d25479565e0835985a31f44ea200f60000d81e82000182\
             00581cad479f8ba8af974f04ded7224d8175b0b2dc729ffd32edfeee8d6186d901028080f600\
             02f6f6f6";

    #[test]
    fn stake_pool_states_are_those_of_cardano_node() {
        let queried = |id: &str, vrf: &str, account: &str, delegators: &[&str]| {
            let hash = |hex: &str| hex::decode(hex).unwrap();
            QueriedStakePoolState {
                pool: LedgerStakePoolState {
                    params: PoolParamsSnapshot {
                        pool_id: hash(id),
                        vrf_keyhash: hash(vrf),
                        margin_num: 0,
                        margin_den: 1,
                        reward_account: [&[0xe0][..], &hash(account)].concat(),
                        ..Default::default()
                    },
                    deposit: 0,
                    delegators: delegators
                        .iter()
                        .map(|key| (0, hash(key).try_into().unwrap()))
                        .collect(),
                },
                retiring: None,
                future_params: None,
            }
        };
        let pools = [
            queried(
                "eb4056f0e57d08bd736821f67cd5f0bb4060f9a41bb21a0040e45817",
                "279089c80f394a5ee9cf30b6756404197cf9d25479565e0835985a31f44ea200",
                "ad479f8ba8af974f04ded7224d8175b0b2dc729ffd32edfeee8d6186",
                &[
                    "e946de6b634d496fc310580abe31bd330a62bde7550a4cb547362f07",
                    "d20086fadc72bf4b5abed8b960bce675ecaa0c04c7f3c26a4fd9a294",
                ],
            ),
            queried(
                "7fd9b11be6163f5ffa473be52a79fb97a8a26b33a26bb94f5ce913f4",
                "d9615ae7540930716fa3407be211ea458e3d6069b19e7999772975d252ebda33",
                "19d869836b0f5e4cd567afb5d1d55cc9dda621262f5868e18e2a0275",
                &["60fd20bac73ff363371ba9d997cf321d5e4801703932fd696e898571"],
            ),
        ];
        let reply = |with| bytes(|enc| encode_queried_stake_pool_states(enc, &pools, with));
        assert_eq!(reply(true), format!("a2{TWO_POOLS}"));
        assert_eq!(reply(false), format!("a2{TWO_POOLS_WITHOUT_DELEGATORS}"));
    }

    /// The replies of cardano-node 12.0.1 on preview, in Dijkstra, for the pool `8d9f06..a78e`, which
    /// has registered a BLS key: what is the same in both, then the delegators.
    const POOL_WITH_KEY: &str =
        "581c8d9f062d9596ca8cb14f1554f55c18d16e002afa7b506fb796c705a78e5820c6101304925fa6\
         92ae1a48987362de864ba8b54c2a9a0398fa570ffcbd6186b38258c00f169fbce13f207f2e01c66d\
         83bf898518961c3defaef3a294c53a265ca067899d2b9665d2a1ed4000c3bedc91f896140b985a03\
         702c7b4d6be6230bedb3e742e3d605808065d0facde3d8ed77114a958e1d247fd6774dc70794d3c4\
         c8f7f74f13efc3daeb89a4bec5c4924f2383416e56fd43f6a80bf6c2f9a7e68b5072ff2d918b1a7b\
         fb657e57626d046448c2eb8105ffa2b8fe47d65b7c71d6ecb40d8fe63eb5079a1608da3b213e834d\
         df7d85784c6f95d0cc1b67027422f763c4ea6f2d1905f71a3b9aca001a0a21fe80d81e8201186482\
         00581c81d8f1f24b7ee16842edbfd4013b1b173552758be2dd68a616e26422d9010281581c81d8f1\
         f24b7ee16842edbfd4013b1b173552758be2dd68a616e26422818400190bb94449353565f6f61a1d\
         cd650002";

    #[test]
    fn a_stake_pool_state_with_a_key_is_that_of_cardano_node() {
        let hash = |hex: &str| hex::decode(hex).unwrap();
        let owner = "81d8f1f24b7ee16842edbfd4013b1b173552758be2dd68a616e26422";
        let delegator = "233e61c0f66148941b229d16fda56fe02ba12aca677a1d61bcb78b97";
        let key =
            "0f169fbce13f207f2e01c66d83bf898518961c3defaef3a294c53a265ca067899d2b9665d2a1ed40\
         00c3bedc91f896140b985a03702c7b4d6be6230bedb3e742e3d605808065d0facde3d8ed77114a95\
         8e1d247fd6774dc70794d3c4c8f7f74f13efc3daeb89a4bec5c4924f2383416e56fd43f6a80bf6c2\
         f9a7e68b5072ff2d918b1a7bfb657e57626d046448c2eb8105ffa2b8fe47d65b7c71d6ecb40d8fe6\
         3eb5079a1608da3b213e834ddf7d85784c6f95d0cc1b67027422f763c4ea6f2d";
        let queried = QueriedStakePoolState {
            pool: LedgerStakePoolState {
                params: PoolParamsSnapshot {
                    pool_id: hash("8d9f062d9596ca8cb14f1554f55c18d16e002afa7b506fb796c705a7"),
                    vrf_keyhash: hash(
                        "c6101304925fa692ae1a48987362de864ba8b54c2a9a0398fa570ffcbd6186b3",
                    ),
                    bls_key: Some(RegisteredBlsKey::Active {
                        public_key: hash(key),
                        registered_in: EpochNo(1527),
                    }),
                    pledge: 1_000_000_000,
                    cost: 170_000_000,
                    margin_num: 1,
                    margin_den: 100,
                    reward_account: [&[0xe0][..], &hash(owner)].concat(),
                    owners: vec![hash(owner)],
                    relays: vec![RelaySnapshot::SingleHostAddr {
                        port: Some(3001),
                        ipv4: Some([73, 53, 53, 101]),
                        ipv6: None,
                    }],
                    ..Default::default()
                },
                deposit: 500_000_000,
                delegators: [owner, delegator]
                    .map(|key| (0, hash(key).try_into().unwrap()))
                    .into(),
            },
            retiring: None,
            future_params: None,
        };
        let pools = [queried];
        let reply = |with| bytes(|enc| encode_queried_stake_pool_states(enc, &pools, with));
        assert_eq!(reply(false), format!("a1{POOL_WITH_KEY}f6f6f6"));
        let delegators = format!("d90102828200581c{delegator}8200581c{owner}");
        assert_eq!(reply(true), format!("a1{POOL_WITH_KEY}{delegators}f6f6"));
    }

    /// What those pools do not have, by `EncCBOR QueryResultStakePoolState`.
    #[test]
    fn a_stake_pool_state_may_have_a_key_a_retirement_and_new_parameters() {
        let params = PoolParamsSnapshot {
            pool_id: vec![1; 28],
            vrf_keyhash: vec![2; 32],
            pledge: 5,
            cost: 6,
            margin_den: 1,
            reward_account: [&[0xf0][..], &[3; 28]].concat(),
            ..Default::default()
        };
        let (key, key_bytes) = active();
        let queried = QueriedStakePoolState {
            pool: LedgerStakePoolState {
                params: PoolParamsSnapshot {
                    bls_key: key,
                    metadata_url: Some("u".into()),
                    metadata_hash: Some(vec![4; 32]),
                    ..params.clone()
                },
                deposit: 7,
                delegators: vec![],
            },
            retiring: Some(8),
            future_params: Some(params.clone()),
        };
        // `null`, not an empty list, stands for what is not there, so a key is not in a list.
        let key = key_bytes.strip_prefix("81").unwrap();
        let (id, vrf) = ("01".repeat(28), "02".repeat(32));
        let (account, hash) = ("03".repeat(28), "04".repeat(32));
        let future = bytes(|enc| encode_pool_params(enc, &params));
        assert_eq!(
            bytes(|enc| encode_queried_stake_pool_states(enc, &[queried], false)),
            format!(
                "a1581c{id}8e5820{vrf}{key}0506d81e8200018201581c{account}d9010280808261755820{hash}\
                 0700f608{future}"
            )
        );
    }

    #[test]
    fn the_ledger_state_has_the_keys_in_use_and_the_announcement() {
        let of = |last_eb_announcement| {
            let detail = LedgerStateDetail {
                bls_key_hashes: vec![[2; 32], [1; 32]],
                last_eb_announcement,
                ..Default::default()
            };
            let mut buf = Vec::new();
            encode_ledger_state(
                &mut minicbor::Encoder::new(&mut buf),
                &Default::default(),
                &[],
                &[],
                &Default::default(),
                &[],
                &detail,
            );
            buf
        };
        let none = of(None);
        assert_eq!((none[0], none.last()), (0x83, Some(&0x80)));

        let mut d = minicbor::Decoder::new(&none);
        d.array().unwrap();
        assert_eq!(d.array().unwrap(), Some(3), "CertState");
        d.skip().unwrap(); // VState
        assert_eq!(d.array().unwrap(), Some(5), "PState");
        for _ in 0..4 {
            d.skip().unwrap();
        }
        let start = d.position();
        d.skip().unwrap();
        let hashes = format!("d90102825820{}5820{}", "01".repeat(32), "02".repeat(32));
        assert_eq!(hex::encode(&none[start..d.position()]), hashes);

        // [[hash, size], slot, header, applied]
        let (hash, header) = ("eb".repeat(32), "4e".repeat(32));
        let eb = format!("8184825820{hash}14075820{header}f5");
        let with = hex::encode(of(Some(announcement())));
        let same = hex::encode(&none[..none.len() - 1]);
        assert_eq!(with, format!("{same}{eb}"));
    }

    #[test]
    fn the_chain_dep_state_has_a_ninth_field_in_dijkstra() {
        let state = |origin, leios: Option<&Option<EbAnnouncement>>| {
            bytes(|enc| {
                let n = [0u8; 32];
                encode_debug_chain_dep_state(enc, 7, origin, &[], &n, &n, &n, &n, &n, &n, leios)
            })
        };
        let eb = Some(announcement());
        let conway = state(false, None);
        // The counters and the six nonces are the same.
        let rest = conway.strip_prefix("888107").expect("[[slot], ..]");
        assert_eq!(state(true, None), format!("8880{rest}"));
        assert_eq!(state(false, Some(&None)), format!("898107{rest}8100"));
        assert_eq!(state(true, Some(&None)), format!("8980{rest}8100"));
        let (issuer, hash) = ("15".repeat(28), "eb".repeat(32));
        assert_eq!(
            state(false, Some(&eb)),
            format!("898107{rest}820283581c{issuer}5820{hash}14")
        );
    }
}
