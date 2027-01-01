//! Stake and delegation query handlers (tags 10, 16, 17, 18, 19, 20, 21, 22).

use std::collections::{BTreeSet, HashMap};

use num_bigint::BigInt;
use num_rational::BigRational;
use tracing::debug;

use super::filter::{
    filter_arg, filter_arg_binary, filter_arg_era, read_credential, read_pool_id, restrict_keys,
    OnEmptySet, SetArgShape,
};
use crate::ledger_peers::accumulate_big_ledger_stake;
use crate::node::n2c_query::types::{
    LedgerPeerSnapshotPools, NodeStateSnapshot, PoolRewardInfo, PoolStakeSnapshotEntry,
    QueryResult, RewardParamsSnapshot, StakeSnapshotsResult,
};

/// Handle GetFilteredDelegationsAndRewardAccounts (tag 10).
///
/// Argument: tag(258) Set<Credential> where Credential = [0|1, hash(28)]
pub(crate) fn handle_filtered_delegations(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetFilteredDelegationsAndRewardAccounts");
    // `queryStakePoolDelegsAndRewards nes creds` is `accountsMap
    // \`Map.restrictKeys\` creds` with no `null` guard, so an empty set selects
    // nothing. dugite answered with every account until #963.
    // `fromEraCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L847.
    let filter_creds = match filter_arg_era(
        decoder,
        "GetFilteredDelegationsAndRewardAccounts",
        state.era,
        read_credential,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    match filter_creds {
        None => QueryResult::StakeAddressInfo(state.stake_addresses.clone()),
        Some(creds) => {
            // `Map.restrictKeys` over `Credential`: the match is on the
            // discriminator AND the hash, so asking for a key credential does
            // not return the script account with the same 28 bytes.
            let filtered = restrict_keys(
                &state.stake_addresses,
                creds.iter().map(|(t, h)| (*t, h.as_slice())),
                |s| (s.credential_type, s.credential_hash.as_slice()),
            );
            QueryResult::StakeAddressInfo(filtered)
        }
    }
}

/// Handle GetStakePools (tag 16) -- returns Set<KeyHash StakePool>.
pub(crate) fn handle_stake_pools(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetStakePools");
    let pool_ids: Vec<Vec<u8>> = state
        .stake_pools
        .iter()
        .map(|p| p.pool_id.clone())
        .collect();
    QueryResult::StakePools(pool_ids)
}

/// Handle GetStakePoolParams (tag 17).
///
/// Argument: `Set (KeyHash StakePool)` — `tag(258)` + array, no `Maybe`.
///
/// An empty set selects **no** pools: `queryPoolParameters` is
/// `Map.restrictKeys pools poolKeys`, with no `null` guard
/// (cardano-ledger `Cardano/Ledger/Api/State/Query.hs`).
pub(crate) fn handle_stake_pool_params(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetStakePoolParams");
    // `fromCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L854.
    let filter_pools = match filter_arg_binary(
        decoder,
        "GetStakePoolParams",
        SetArgShape::Required,
        OnEmptySet::NoItems,
        read_pool_id,
        Ord::cmp,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    match filter_pools {
        None => QueryResult::PoolParams(state.pool_params_entries.clone()),
        Some(ids) => {
            let filtered = restrict_keys(
                &state.pool_params_entries,
                ids.iter().map(|id| id.as_slice()),
                |p| p.pool_id.as_slice(),
            );
            QueryResult::PoolParams(filtered)
        }
    }
}

/// Handle GetPoolState (tag 19) -- returns QueryPoolStateResult.
///
/// Wire format: array(4) [poolParams_map, futurePoolParams_map, retiring_map, deposits_map]
///
/// Argument: `Maybe (Set (KeyHash StakePool))` — `array(0)` for `Nothing`,
/// `array(1) <set>` for `Just`.
///
/// `queryPoolState nes mPoolKeys` builds
/// `f = case mPoolKeys of Nothing -> id; Just keys -> (`Map.restrictKeys` keys)`
/// and applies that **one** `f` to every map in the result, so an empty `Just`
/// selects nothing (cardano-ledger `Cardano/Ledger/Api/State/Query.hs`).
pub(crate) fn handle_pool_state(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetPoolState");
    // `fromCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L856.
    let filter_pools = match filter_arg_binary(
        decoder,
        "GetPoolState",
        SetArgShape::Optional,
        OnEmptySet::NoItems,
        read_pool_id,
        Ord::cmp,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };

    let pool_params = match &filter_pools {
        None => state.pool_params_entries.clone(),
        Some(ids) => restrict_keys(
            &state.pool_params_entries,
            ids.iter().map(|id| id.as_slice()),
            |p| p.pool_id.as_slice(),
        ),
    };

    // `mkQueryPoolStateResult` applies the same restriction to `psRetiring`.
    let retiring: Vec<(Vec<u8>, u64)> = match &filter_pools {
        None => state.pending_retirements.clone(),
        Some(ids) => restrict_keys(
            &state.pending_retirements,
            ids.iter().map(|id| id.as_slice()),
            |(id, _)| id.as_slice(),
        ),
    };

    // `qpsrFutureStakePoolParams = f $ psFutureStakePoolParams ps` and `qpsrDeposits =
    // Map.map (fromCompact . spsDeposit) restrictedStakePools` (cardano-ledger rev 95b369053fd3,
    // `Api/State/Query.hs` L501-508): the same restriction as the current pools, and each pool's
    // OWN deposit, the one it paid at registration, not today's `ppPoolDeposit`.
    let future_pool_params = match &filter_pools {
        None => state.future_pool_params_entries.clone(),
        Some(ids) => restrict_keys(
            &state.future_pool_params_entries,
            ids.iter().map(|id| id.as_slice()),
            |p| p.pool_id.as_slice(),
        ),
    };
    let own_deposit: std::collections::HashMap<&[u8], u64> = state
        .pool_deposit_entries
        .iter()
        .map(|(id, d)| (id.as_slice(), *d))
        .collect();
    let deposits: Vec<(Vec<u8>, u64)> = pool_params
        .iter()
        .map(|p| {
            // The snapshot carries an entry for every registered pool (`pool_own_deposit` in
            // `node/query.rs`). A missing one reads as 0, the same rule that function applies,
            // never as today's `ppPoolDeposit`.
            let deposit = own_deposit.get(p.pool_id.as_slice()).copied().unwrap_or(0);
            (p.pool_id.clone(), deposit)
        })
        .collect();

    QueryResult::PoolState {
        pool_params,
        future_pool_params,
        retiring,
        deposits,
    }
}

/// Handle GetStakeDistribution2 (tag 37).
///
/// Returns: array(2)[pool_map, total_active_stake]
/// Each pool entry: array(3)[stake_rational, compact_lovelace, vrf_hash]
///
/// total_active_stake is the live stake of every account with a delegation, as
/// `poolsByTotalStakeFraction` takes it from `currentSnapshot` (cardano-ledger
/// 8af7a3a915, `Shelley/API/Wallet.hs` L185-202). The sum over `stake_pools` would
/// leave out what is delegated to a pool that is not registered.
pub(crate) fn handle_stake_distribution2(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetStakeDistribution2");
    let total_active_stake = state.total_active_stake.max(1); // NonZero
    QueryResult::StakeDistribution2 {
        pools: state.stake_pools.clone(),
        total_active_stake,
    }
}

/// Handle GetStakePoolState (tag 40), `[40, Maybe (Set (KeyHash StakePool)), Bool]`: the state of
/// every registered pool or of those asked for, one that is not registered being left out, with
/// the delegators if the last argument is true (cardano-ledger 12.0.1 `Api/State/Query.hs`
/// L663-703).
pub(crate) fn handle_stake_pool_state(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetStakePoolState");
    // `fromCBOR` twice, ouroboros-consensus 12.0.1 `Shelley/Ledger/Query.hs` L901-904.
    let asked = match filter_arg_binary(
        decoder,
        "GetStakePoolState",
        SetArgShape::Optional,
        OnEmptySet::NoItems,
        read_pool_id,
        Ord::cmp,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    let with_delegators = match decoder.bool() {
        Ok(with) => with,
        Err(e) => {
            return QueryResult::Error(format!(
                "GetStakePoolState: the last argument is not a Bool: {e}"
            ))
        }
    };
    let detail = &state.ledger_detail;
    let pools = match asked {
        None => detail.stake_pools.clone(),
        Some(ids) => restrict_keys(
            &detail.stake_pools,
            ids.iter().map(|id| id.as_slice()),
            |pool| pool.params.pool_id.as_slice(),
        ),
    };
    let retiring: std::collections::HashMap<&[u8], u64> = state
        .pending_retirements
        .iter()
        .map(|(id, epoch)| (id.as_slice(), *epoch))
        .collect();
    let future: std::collections::HashMap<&[u8], _> = detail
        .future_pool_params
        .iter()
        .map(|params| (params.pool_id.as_slice(), params))
        .collect();
    let pools = pools
        .into_iter()
        .map(|pool| super::types::QueriedStakePoolState {
            retiring: retiring.get(pool.params.pool_id.as_slice()).copied(),
            future_params: future
                .get(pool.params.pool_id.as_slice())
                .map(|params| (*params).clone()),
            pool,
        })
        .collect();
    QueryResult::StakePoolState {
        pools,
        with_delegators,
    }
}

/// Handle GetLeiosCommittee (tag 41): that of the `set` snapshot votes in this epoch, that of the
/// `mark` in the next (cardano-ledger 12.0.1 `Api/State/Query.hs` L1105-1118).
pub(crate) fn handle_leios_committee(state: &NodeStateSnapshot) -> QueryResult {
    let of = |snapshot: &super::types::SnapshotStakeData| snapshot.leios.committee.clone();
    QueryResult::LeiosCommittee {
        current: of(&state.snap_set),
        future: of(&state.snap_mark),
    }
}

/// Handle GetPoolDistr2 (tag 36).
///
/// Argument: `Maybe (Set (KeyHash StakePool))`, as for [`handle_pool_state`].
///
/// total_active_stake is the denominator for the per-pool stake rational and
/// always reflects ALL delegated stake (including orphaned delegations to retired
/// pools), regardless of whether a pool filter was applied.  This matches the
/// Haskell PoolDistr total field which is global, not filtered.
pub(crate) fn handle_pool_distr2(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetPoolDistr2");
    // `fromCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L885.
    let filter_pools = match filter_arg_binary(
        decoder,
        "GetPoolDistr2",
        SetArgShape::Optional,
        OnEmptySet::NoItems,
        read_pool_id,
        Ord::cmp,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    // `pdTotalActiveStake` is the `set` snapshot's own `ssTotalActiveStake`,
    // not the live total (#964).
    let total_active_stake = state.pool_distr_total_active_stake.max(1); // NonZero
    match filter_pools {
        None => QueryResult::PoolDistr2 {
            pools: state.pool_distr.clone(),
            total_active_stake,
        },
        Some(ids) => {
            let filtered =
                restrict_keys(&state.pool_distr, ids.iter().map(|id| id.as_slice()), |p| {
                    p.pool_id.as_slice()
                });
            QueryResult::PoolDistr2 {
                pools: filtered,
                total_active_stake,
            }
        }
    }
}

/// Handle GetSPOStakeDistr (tag 30) — filtered SPO stake distribution.
///
/// Argument: tag(258) Set<KeyHash StakePool>
/// Returns: Map<pool_hash(28), Coin> — SPO voting power per pool (lovelace).
///
/// NOTE: This is NOT the same as GetStakeDistribution2 (tag 37) which uses
/// IndividualPoolStake (rational, stake, VRF hash). GetSPOStakeDistr returns a plain
/// map from pool key hash to absolute stake in lovelace: the stake RATIFY counts,
/// frozen in the DRep pulser with the proposal deposits in it
/// (cardano-ledger 8af7a3a915, `Api/State/Query.hs` L288-299):
///
/// ```haskell
/// querySPOStakeDistr nes keys
///   | null keys = Map.map fromCompact distr
///   | otherwise = Map.map fromCompact $ distr `Map.restrictKeys` keys
///   where distr = psPoolDistr . fst $ finishedPulserState nes
/// ```
pub(crate) fn handle_spo_stake_distr(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetSPOStakeDistr");
    // `querySPOStakeDistr nes keys | null keys = <every pool>` — this query does
    // carry the explicit `null` guard, so unlike GetStakePoolParams (tag 17) an
    // empty set here means everything.
    let filter_pools = match filter_arg(
        decoder,
        "GetSPOStakeDistr",
        SetArgShape::Required,
        OnEmptySet::AllItems,
        read_pool_id,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    let entries: Vec<(Vec<u8>, u64)> = match filter_pools {
        None => state.spo_voting_stake.clone(),
        Some(ids) => {
            // `fromEraCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L871.
            if let Err(e) = super::filter::refuse_repeats(state.era, "GetSPOStakeDistr", &ids) {
                return *e;
            }
            restrict_keys(
                &state.spo_voting_stake,
                ids.iter().map(|id| id.as_slice()),
                |(pool, _)| pool.as_slice(),
            )
        }
    };
    QueryResult::SPOStakeDistr(entries)
}

/// Handle GetStakeSnapshots (tag 20).
///
/// Argument: `Maybe (Set (KeyHash StakePool))` — `array(0)` for `Nothing`,
/// `array(1) <set>` for `Just`.
///
/// `queryStakeSnapshots nes mPoolIds` (cardano-ledger rev 8af7a3a915a2,
/// `Cardano/Ledger/Api/State/Query.hs` L655-712) branches on the major version of
/// `curPParams`:
///
/// * below 11, `Just ids` answers EVERY id asked for (`Map.fromSet mkStakeSnapshot
///   poolIds`), with zeros for a pool that is in no snapshot; `Nothing` answers the pools
///   that have a delegator in mark, set or go, zero stake included;
/// * from 11 on, both answer only pools with stake in at least one snapshot
///   (`guard (fold [markPoolStake, setPoolStake, goPoolStake] > Just mempty)`).
///
/// An empty `Just` yields an empty map in both.
///
/// Before the fix for issue #406 the argument was ignored entirely and the
/// response always contained every pool. This both violated the wire protocol
/// (trailing CBOR bytes in the decoder) and broke compatibility with
/// `cardano-cli query stake-snapshot --stake-pool-id <id>`. #963 then found the
/// filter still inert on the wire, because the `Maybe` wrapper was unhandled.
pub(crate) fn handle_stake_snapshots(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetStakeSnapshots");
    // `fromCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L857.
    let filter_pools = match filter_arg_binary(
        decoder,
        "GetStakeSnapshots",
        SetArgShape::Optional,
        OnEmptySet::NoItems,
        read_pool_id,
        Ord::cmp,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    let snapshots = &state.stake_snapshots;
    let only_with_stake =
        state.protocol_params.protocol_version_major >= STAKE_SNAPSHOTS_ONLY_WITH_STAKE_PV;
    let mut pools = match filter_pools {
        // `StakeSnapshotsResult::pools` holds the pools with a delegator in any snapshot.
        None => snapshots.pools.clone(),
        Some(ids) => {
            let known: HashMap<&[u8], &PoolStakeSnapshotEntry> = snapshots
                .pools
                .iter()
                .map(|p| (p.pool_id.as_slice(), p))
                .collect();
            ids.into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|pool_id| match known.get(pool_id.as_slice()) {
                    Some(entry) => (*entry).clone(),
                    None => PoolStakeSnapshotEntry {
                        pool_id,
                        mark_stake: 0,
                        set_stake: 0,
                        go_stake: 0,
                    },
                })
                .collect()
        }
    };
    if only_with_stake {
        pools.retain(|p| p.mark_stake > 0 || p.set_stake > 0 || p.go_stake > 0);
    }
    // The totals are the snapshots' own `ssTotalActiveStake`, whatever was asked for.
    QueryResult::StakeSnapshots(StakeSnapshotsResult {
        pools,
        total_mark_stake: snapshots.total_mark_stake,
        total_set_stake: snapshots.total_set_stake,
        total_go_stake: snapshots.total_go_stake,
    })
}

/// The major protocol version from which `GetStakeSnapshots` answers only pools with stake
/// (`version < natVersion @11` in `queryStakeSnapshots`).
const STAKE_SNAPSHOTS_ONLY_WITH_STAKE_PV: u64 = 11;

/// Handle GetStakeDelegDeposits (tag 22).
///
/// Argument: tag(258) Set<Credential>
/// Returns: Map<Credential, Coin> -- deposit amount per registered stake credential
pub(crate) fn handle_stake_deleg_deposits(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetStakeDelegDeposits");
    // Upstream answers this one with `Set.foldl\' lookupInsert Map.empty
    // stakeCreds` — it iterates the *requested* set, so an empty set yields an
    // empty map. dugite answered with every deposit until #963. The set is read with
    // `fromCBOR` (ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L858).
    let filter_creds = match filter_arg_binary(
        decoder,
        "GetStakeDelegDeposits",
        SetArgShape::Required,
        OnEmptySet::NoItems,
        read_credential,
        super::encoding::cmp_ledger_credential,
    ) {
        Ok(f) => f,
        Err(e) => return *e,
    };
    match filter_creds {
        None => QueryResult::StakeDelegDeposits(state.stake_deleg_deposits.clone()),
        Some(creds) => {
            let filtered = restrict_keys(
                &state.stake_deleg_deposits,
                creds.iter().map(|(t, h)| (*t, h.as_slice())),
                |d| (d.credential_type, d.credential_hash.as_slice()),
            );
            QueryResult::StakeDelegDeposits(filtered)
        }
    }
}

/// Handle GetRewardInfoPools (tag 18).
///
/// `getRewardInfoPools globals nes` (cardano-ledger 95b369053fd3
/// `Shelley/API/Wallet.hs` L327-361) reads the CURRENT snapshot (`currentSnapshot`: the live
/// instant stake, not mark/set/go) and the non-myopic state:
///
/// * `RewardParams`: `nOpt` and `a0` from the protocol parameters, `rPot` = `rewardPotNM`,
///   `totalStake` = `getTotalStake` = `maxLovelaceSupply - reserves`;
/// * one `RewardInfoPool` per REGISTERED pool (`resetStakePoolsSnapShot` over `psStakePools`,
///   a pool nobody delegates to included): `stake` its delegators' stake, `ownerStake` the
///   stake of its owners that delegate to it (`spssSelfDelegatedOwnersStake`), pledge, cost and
///   margin from its parameters, and `performanceEstimate = percentile' (histLookup poolId)`,
///   where a pool with no likelihood history reads `mempty`.
pub(crate) fn handle_reward_info_pools(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetRewardInfoPools");
    let (params, pools) = current_pools(state);
    QueryResult::RewardInfoPools(params, pools)
}

/// The registered pools in the current snapshot, as `GetRewardInfoPools` and
/// `GetNonMyopicMemberRewards` read them (see [`handle_reward_info_pools`]).
pub(super) fn current_pools(
    state: &NodeStateSnapshot,
) -> (RewardParamsSnapshot, Vec<PoolRewardInfo>) {
    let params = RewardParamsSnapshot {
        n_opt: u16::try_from(state.protocol_params.n_opt).unwrap_or(u16::MAX),
        a0: (
            state.protocol_params.a0_num,
            state.protocol_params.a0_den.max(1),
        ),
        r_pot: state.non_myopic.reward_pot,
        total_stake: state.max_lovelace_supply.saturating_sub(state.reserves),
    };

    let pool_params_map: std::collections::HashMap<
        &[u8],
        &crate::node::n2c_query::types::PoolParamsSnapshot,
    > = state
        .pool_params_entries
        .iter()
        .map(|pp| (pp.pool_id.as_slice(), pp))
        .collect();

    // The stake of each pool's owners that delegate to it, from one pass over the accounts:
    // `selfDelegatedOwners` are the owners whose `KeyHashObj` is among the pool's delegators.
    let mut owners_of: std::collections::HashMap<&[u8], Vec<&[u8]>> =
        std::collections::HashMap::new();
    for pp in state.pool_params_entries.iter() {
        for owner in &pp.owners {
            owners_of
                .entry(owner.as_slice())
                .or_default()
                .push(pp.pool_id.as_slice());
        }
    }
    let mut owner_stake: std::collections::HashMap<&[u8], u64> = std::collections::HashMap::new();
    if !owners_of.is_empty() {
        for account in &state.stake_addresses {
            if account.credential_type != 0 {
                continue;
            }
            let (Some(pools), Some(delegated)) = (
                owners_of.get(account.credential_hash.as_slice()),
                account.delegated_pool.as_ref(),
            ) else {
                continue;
            };
            if let Some(pool_id) = pools.iter().find(|p| **p == delegated) {
                *owner_stake.entry(*pool_id).or_default() += account.active_stake;
            }
        }
    }

    let histories: std::collections::HashMap<&[u8], &Vec<f32>> = state
        .non_myopic
        .likelihoods
        .iter()
        .map(|(pool, weights)| (pool.as_slice(), weights))
        .collect();
    let mempty = vec![0.0f32; dugite_ledger::state::SAMPLE_SIZE];

    let mut pools = Vec::new();
    for pool in &state.stake_pools {
        let Some(pp) = pool_params_map.get(pool.pool_id.as_slice()) else {
            continue;
        };
        let history = histories
            .get(pool.pool_id.as_slice())
            .copied()
            .unwrap_or(&mempty);
        pools.push(PoolRewardInfo {
            pool_id: pool.pool_id.clone(),
            stake: pool.stake,
            owner_pledge: pp.pledge,
            owner_stake: owner_stake
                .get(pool.pool_id.as_slice())
                .copied()
                .unwrap_or(0),
            cost: pp.cost,
            margin: (pp.margin_num, pp.margin_den.max(1)),
            performance: dugite_ledger::state::performance_estimate(history),
        });
    }
    (params, pools)
}

/// Handle QueryStakePoolDefaultVote (tag 35) — single pool default vote.
///
/// `defaultStakePoolVote` (cardano-ledger 8af7a3a915, `Conway/Governance.hs` L564-581) goes by the
/// vote delegation of the pool's REWARD ACCOUNT, not of its owners or its operator:
/// - `DRepAlwaysAbstain` → `DefaultAbstain` = 1
/// - `DRepAlwaysNoConfidence` → `DefaultNoConfidence` = 2
/// - another DRep, no delegation, an unregistered account or an unknown pool → `DefaultNo` = 0
///
/// Argument: single KeyHash StakePool (28 bytes) — NOT a Set
/// Returns: bare word8 (DefaultVote)
pub(crate) fn handle_pool_default_vote(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: QueryStakePoolDefaultVote");

    // `fromEraCBOR`, ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs`: what is no hash of
    // 28 bytes does not decode, and is not an unknown pool.
    let pool_hash = match read_pool_id(decoder, 0) {
        Ok(pool_hash) => pool_hash,
        Err(e) => return QueryResult::Error(format!("QueryStakePoolDefaultVote: {e}")),
    };

    let drep_type = state
        .pool_params_entries
        .iter()
        .find(|pp| pp.pool_id == pool_hash)
        .and_then(|pp| pp.reward_account.split_first())
        .and_then(|(header, hash)| {
            // Bit 4 of the header: a script. The same hash as a key is another account.
            let credential_type = u8::from(header & 0x10 != 0);
            state
                .vote_delegatees
                .iter()
                .find(|v| v.credential_type == credential_type && v.credential_hash == hash)
        })
        .map(|v| v.drep_type);
    QueryResult::StakePoolDefaultVote(match drep_type {
        Some(2) => 1,
        Some(3) => 2,
        _ => 0,
    })
}

/// Handle GetLedgerPeerSnapshot (tag 34), for the big ledger peers or for all.
///
/// ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L425-446:
///
/// ```haskell
/// GetLedgerPeerSnapshot kind ->
///   let allPools = second (fmap stakePoolRelayAccessPoint) <$> getPeers lst
///       bigLedgerPools = accumulateBigLedgerStake allPools
///       magic = getNetworkMagic cfg.getExtLedgerCfg.topLevelConfigBlock
///       point = .. shelleyLedgerTipPoint lst ..
/// ```
///
/// The shares of all pools are `individualPoolStake`, of the whole active stake
/// (cardano-ledger-api `queryStakePoolRelays`): they add up to less than 1 when a pool has
/// no usable relay. Those of the big ones are of the stake of the pools listed.
pub(crate) fn handle_ledger_peer_snapshot(state: &NodeStateSnapshot, big: bool) -> QueryResult {
    debug!(big, "Query: GetLedgerPeerSnapshot");
    let pools = if big {
        LedgerPeerSnapshotPools::Big(accumulate_big_ledger_stake(&state.ledger_pools))
    } else {
        let total = BigInt::from(state.pool_distr_total_active_stake.max(1));
        LedgerPeerSnapshotPools::All(
            state
                .ledger_pools
                .iter()
                .map(|p| {
                    let share = BigRational::new(BigInt::from(p.stake), total.clone());
                    (share, p.relays.clone())
                })
                .collect(),
        )
    };
    QueryResult::LedgerPeerSnapshot {
        point: state.tip.point.clone(),
        network_magic: state.network_magic,
        pools,
    }
}

#[cfg(test)]
mod tests {
    /// Reply bytes of `test_pool_state_all_pools_reply_bytes`: produced by dugite's encoder and
    /// checked field by field against `StakePoolParams`/`StakePoolRelay` `EncCBOR` (cardano-ledger
    /// rev 95b369053fd3). NOT a cardano-node capture.
    const POOL_STATE_ALL_POOLS_REPLY: &str =
        "82048184a2581c0101010101010101010101010101010101010101010101010101010189581c01010101010101010101010101010101010101010101010101010101582007070707070707070707070707070707070707070707070707070707070707071a000f42401a1443fd00d81e82031864581de005050505050505050505050505050505050505050505050505050505d9010281581c09090909090909090909090909090909090909090909090909090909848400190bb94401020304f68301f67172656c61792e6578616d706c652e636f6d82026d6d2e6578616d706c652e636f6d8400f6f6500909090909090909090909090909090982781868747470733a2f2f782e6578616d706c652f6d2e6a736f6e58200303030303030303030303030303030303030303030303030303030303030303581c0202020202020202020202020202020202020202020202020202020289581c02020202020202020202020202020202020202020202020202020202582007070707070707070707070707070707070707070707070707070707070707071a000f42401a1443fd00d81e82031864581de005050505050505050505050505050505050505050505050505050505d9010281581c09090909090909090909090909090909090909090909090909090909848400190bb94401020304f68301f67172656c61792e6578616d706c652e636f6d82026d6d2e6578616d706c652e636f6d8400f6f65009090909090909090909090909090909f6a0a0a2581c010101010101010101010101010101010101010101010101010101011a1dcd6500581c020202020202020202020202020202020202020202020202020202021a1dcd6500";
    use super::*;
    use crate::node::n2c_query::types::{
        NodeStateSnapshot, PoolDistrEntry, PoolParamsSnapshot, ProtocolParamsSnapshot,
        StakePoolSnapshot,
    };

    fn make_state_with_pools() -> NodeStateSnapshot {
        // Every delegation goes to one of the two pools, so the total is the sum of
        // their stakes: 600M + 400M = 1B. `total_active_stake` is the live one, for
        // GetStakeDistribution2; GetPoolDistr2 has `pool_distr_total_active_stake`.
        let total_active_stake = 1_000_000_000u64;
        NodeStateSnapshot {
            reserves: 10_000_000_000,
            protocol_params: ProtocolParamsSnapshot {
                rho_num: 3,
                rho_den: 1000,
                tau_num: 2,
                tau_den: 10,
                ..ProtocolParamsSnapshot::default()
            },
            stake_pools: vec![
                StakePoolSnapshot {
                    pool_id: vec![1u8; 28],
                    stake: 600_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                    bls_key: None,
                },
                StakePoolSnapshot {
                    pool_id: vec![2u8; 28],
                    stake: 400_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                    bls_key: None,
                },
            ],
            total_active_stake: total_active_stake.into(),
            // `GetPoolDistr2` answers from the frozen `set` snapshot, not
            // from `stake_pools` (#964). The fixture mirrors the live pools so
            // the filter tests still read naturally, but through the field the
            // handlers actually use.
            pool_distr: vec![
                PoolDistrEntry {
                    pool_id: vec![1u8; 28],
                    stake: 600_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    delegator_count: 3,
                    bls_key: None,
                },
                PoolDistrEntry {
                    pool_id: vec![2u8; 28],
                    stake: 400_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    delegator_count: 2,
                    bls_key: None,
                },
            ],
            pool_distr_total_active_stake: total_active_stake.into(),
            // Pool 1 carries a 100 ADA proposal deposit, so an answer taken from
            // `stake_pools` or `pool_distr` is visibly wrong.
            spo_voting_stake: vec![(vec![1u8; 28], 700_000_000), (vec![2u8; 28], 400_000_000)],
            pool_params_entries: vec![
                PoolParamsSnapshot {
                    pool_id: vec![1u8; 28],
                    vrf_keyhash: vec![0u8; 32],
                    pledge: 100_000_000,
                    cost: 340_000_000,
                    margin_num: 5,
                    margin_den: 100,
                    reward_account: vec![0u8; 29],
                    owners: vec![],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                    bls_key: None,
                },
                PoolParamsSnapshot {
                    pool_id: vec![2u8; 28],
                    vrf_keyhash: vec![0u8; 32],
                    pledge: 50_000_000,
                    cost: 170_000_000,
                    margin_num: 10,
                    margin_den: 100,
                    reward_account: vec![0u8; 29],
                    owners: vec![],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                    bls_key: None,
                },
            ],
            ..NodeStateSnapshot::default()
        }
    }

    /// Two registered pools carrying every relay form `StakePoolRelay` has, including the
    /// `null` ports and addresses (`encodeNullStrictMaybe`) a real registration can carry.
    fn pools_with_every_relay_form() -> NodeStateSnapshot {
        use crate::node::n2c_query::types::RelaySnapshot;
        let mut state = make_state_with_pools();
        // Each pool's own deposit; the handler reads it from here, not from `pool_deposit`.
        state.pool_deposit_entries =
            vec![(vec![1u8; 28], 500_000_000), (vec![2u8; 28], 500_000_000)];
        state.pool_params_entries = (1..=2u8)
            .map(|i| PoolParamsSnapshot {
                pool_id: vec![i; 28],
                vrf_keyhash: vec![7u8; 32],
                pledge: 1_000_000,
                cost: 340_000_000,
                margin_num: 3,
                margin_den: 100,
                reward_account: {
                    let mut v = vec![0xe0u8];
                    v.extend([5u8; 28]);
                    v
                },
                owners: vec![vec![9u8; 28]],
                relays: vec![
                    RelaySnapshot::SingleHostAddr {
                        port: Some(3001),
                        ipv4: Some([1, 2, 3, 4]),
                        ipv6: None,
                    },
                    RelaySnapshot::SingleHostName {
                        port: None,
                        dns_name: "relay.example.com".into(),
                    },
                    RelaySnapshot::MultiHostName {
                        dns_name: "m.example.com".into(),
                    },
                    RelaySnapshot::SingleHostAddr {
                        port: None,
                        ipv4: None,
                        ipv6: Some([9; 16]),
                    },
                ],
                metadata_url: (i == 1).then(|| "https://x.example/m.json".to_string()),
                metadata_hash: (i == 1).then(|| vec![3u8; 32]),
                bls_key: None,
            })
            .collect();
        state
    }

    /// `GetPoolState` with `Nothing`, through the real handler and the real reply encoder.
    /// `dugite-cli`'s `pool_state_reply_from_the_node_decodes` decodes these same bytes.
    #[test]
    fn test_pool_state_all_pools_reply_bytes() {
        let state = pools_with_every_relay_form();
        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let reply = crate::node::n2c_query::encoding::encode_query_result(&handle_pool_state(
            &state, &mut dec,
        ));
        assert_eq!(hex::encode(&reply), POOL_STATE_ALL_POOLS_REPLY);
    }

    /// Every registered pool is reported, one `RewardInfoPool` each, with the fields of the
    /// 6-field record (and not the 7 that dugite used to write): a pool nobody delegates to
    /// included (`resetStakePoolsSnapShot` maps over `psStakePools`).
    #[test]
    fn test_reward_info_pools_returns_all_pools() {
        let mut state = make_state_with_pools();
        state.max_lovelace_supply = 45_000_000_000_000_000;
        state.protocol_params.n_opt = 500;
        state.protocol_params.a0_num = 3;
        state.protocol_params.a0_den = 10;
        state.non_myopic.reward_pot = 7_777;
        state.stake_pools[1].stake = 0;
        match handle_reward_info_pools(&state) {
            QueryResult::RewardInfoPools(params, pools) => {
                assert_eq!(params.n_opt, 500);
                assert_eq!(params.a0, (3, 10));
                assert_eq!(params.r_pot, 7_777, "rewardPotNM");
                assert_eq!(
                    params.total_stake,
                    45_000_000_000_000_000 - 10_000_000_000,
                    "maxLovelaceSupply - reserves"
                );
                assert_eq!(pools.len(), 2, "the zero-stake pool is reported too");
                assert_eq!(pools[0].pool_id, vec![1u8; 28]);
                assert_eq!(pools[1].pool_id, vec![2u8; 28]);
                assert_eq!(pools[0].stake, 600_000_000);
                assert_eq!(pools[1].stake, 0);
                assert_eq!(pools[0].owner_pledge, 100_000_000);
                assert_eq!(pools[1].owner_pledge, 50_000_000);
                assert_eq!(pools[0].margin, (5, 100));
                assert_eq!(pools[1].margin, (10, 100));
                assert_eq!(pools[0].cost, 340_000_000);
                assert_eq!(pools[1].cost, 170_000_000);
                // No likelihood history: `percentile' mempty`, the median of the prior alone.
                assert_eq!(pools[0].performance, 0.885);
            }
            _ => panic!("Expected RewardInfoPools"),
        }
    }

    /// `ownerStake` is the stake of the owners that delegate TO THIS POOL: an owner delegated
    /// elsewhere, or a script credential with the same hash, does not count.
    #[test]
    fn test_reward_info_pools_owner_stake_counts_only_owners_delegating_to_the_pool() {
        use crate::node::n2c_query::types::StakeAddressSnapshot;
        let mut state = make_state_with_pools();
        state.pool_params_entries[0].owners = vec![vec![0xa1; 28], vec![0xa2; 28], vec![0xa3; 28]];
        let account = |kind: u8, hash: u8, pool: u8, stake: u64| StakeAddressSnapshot {
            credential_hash: [hash; 28],
            credential_type: kind,
            delegated_pool: Some([pool; 28]),
            reward_balance: 0,
            active_stake: stake,
        };
        state.stake_addresses = vec![
            account(0, 0xa1, 1, 1_000), // owner, delegates to the pool: counts
            account(0, 0xa2, 2, 5_000), // owner, delegates to another pool: does not
            account(1, 0xa3, 1, 7_000), // same hash but a SCRIPT credential: does not
            account(0, 0xa4, 1, 9_000), // not an owner: does not
        ];
        match handle_reward_info_pools(&state) {
            QueryResult::RewardInfoPools(_, pools) => assert_eq!(pools[0].owner_stake, 1_000),
            _ => panic!("Expected RewardInfoPools"),
        }
    }

    #[test]
    fn test_reward_info_pools_empty() {
        let state = NodeStateSnapshot::default();
        let result = handle_reward_info_pools(&state);
        match result {
            QueryResult::RewardInfoPools(_, pools) => {
                assert!(pools.is_empty());
            }
            _ => panic!("Expected RewardInfoPools"),
        }
    }

    #[test]
    fn test_spo_stake_distr_no_filter() {
        let state = make_state_with_pools();
        // Empty CBOR: tag(258) + empty array
        let cbor = {
            let mut buf = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.tag(minicbor::data::Tag::new(258)).ok();
            enc.array(0).ok();
            buf
        };
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_spo_stake_distr(&state, &mut dec);
        match result {
            QueryResult::SPOStakeDistr(entries) => {
                assert_eq!(entries.len(), 2);
                // Should be (pool_hash, stake_lovelace) pairs
                assert_eq!(entries[0].0, vec![1u8; 28]);
                assert_eq!(entries[0].1, 700_000_000);
                assert_eq!(entries[1].0, vec![2u8; 28]);
                assert_eq!(entries[1].1, 400_000_000);
            }
            _ => panic!("Expected SPOStakeDistr"),
        }
    }

    #[test]
    fn test_spo_stake_distr_filtered() {
        let state = make_state_with_pools();
        let cbor = {
            let mut buf = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.tag(minicbor::data::Tag::new(258)).ok();
            enc.array(1).ok();
            enc.bytes(&[1u8; 28]).ok();
            buf
        };
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_spo_stake_distr(&state, &mut dec);
        match result {
            QueryResult::SPOStakeDistr(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].0, vec![1u8; 28]);
                assert_eq!(entries[0].1, 700_000_000);
            }
            _ => panic!("Expected SPOStakeDistr"),
        }
    }

    /// The whole reply of `GetLedgerPeerSnapshot`, with the point, the shares and the order
    /// of the pools. The bytes are written by hand from ouroboros-network 2.1.1.0
    /// `LedgerPeers/Type.hs` L252-269, L309-316, L331-370; NOT a cardano-node capture.
    #[test]
    fn the_ledger_peer_snapshot_of_a_ledger_state() {
        use crate::ledger_peers::{LedgerPool, RelayAccessPoint};
        use dugite_primitives::{block::Point, hash::Hash32, time::SlotNo};
        let pool = |stake, name: &str| LedgerPool {
            stake,
            relays: vec![RelayAccessPoint::SrvDomain { name: name.into() }],
        };
        let mut state = NodeStateSnapshot {
            network_magic: 2,
            // 100 of the active stake is with a pool that has no usable relay.
            pool_distr_total_active_stake: 200,
            ledger_pools: vec![pool(90, "a"), pool(10, "b"), pool(0, "c")],
            ..NodeStateSnapshot::default()
        };
        state.tip.point = Point::Specific(SlotNo(5), Hash32::from_bytes([7; 32]));
        let reply = |state: &NodeStateSnapshot, big| {
            let r = handle_ledger_peer_snapshot(state, big);
            hex::encode(crate::node::n2c_query::encoding::strip_wrappers_for_test(
                &crate::node::n2c_query::encoding::encode_query_result(&r),
            ))
        };
        let point = format!("8301055820{}", "07".repeat(32));
        // 90/100 before "b" is not above 9/10, so "b" is big; "c" is not.
        assert_eq!(
            reply(&state, true),
            format!("820283{point}029f8382090a82090a9f82034161ff838201018201 0a9f82034162ffff")
                .replace(' ', "")
        );
        // Of the whole active stake: 9/20, 1/20, 0/1. A pool without stake is listed.
        assert_eq!(
            reply(&state, false),
            format!(
                "820383{point}029f82820914 9f82034161ff82820114 9f82034162ff82820001 9f82034163ffff"
            )
            .replace(' ', "")
        );
        // Before the first block and without pools.
        state.tip.point = Point::Origin;
        state.ledger_pools.clear();
        assert_eq!(reply(&state, true), "8202838100029fff");
        assert_eq!(reply(&state, false), "8203838100029fff");
    }

    /// Haskell `Nothing` — `encodeMaybe Nothing = encodeListLen 0`.
    /// This is what `cardano-cli` sends when no `--stake-pool-id` is given, and
    /// the only encoding that means "every pool" for tags 19/20/21/36.
    fn make_nothing_filter_cbor() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(0).ok();
        buf
    }

    /// An explicitly **empty** `Set` — `tag(258) array(0)`.
    ///
    /// Not the same thing as `Nothing`: `Map.restrictKeys m mempty` is empty, so
    /// for every query whose Haskell handler restricts rather than guarding on
    /// `null`, this selects no pools at all.
    fn make_empty_set_filter_cbor() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(0).ok();
        buf
    }

    /// A bare `Set` of one pool id — `tag(258) array(1) bstr(28)`. This is the
    /// `toCBOR (Set …)` argument of tags 17 and 30.
    fn make_pool_filter_cbor(pool_id: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(1).ok();
        enc.bytes(pool_id).ok();
        buf
    }

    /// The **live** argument `cardano-cli` sends for tags 19/20/21/36:
    /// `toCBOR (Just (Set.singleton poolid))`
    ///   = `array(1)` (the `Maybe`) `tag(258) array(1) bstr(28)` (the `Set`).
    ///
    /// #963: dugite never handled the `array(1)` `Maybe` wrapper, so this exact
    /// shape decoded to an empty filter and every caller answered with *all*
    /// pools. The pre-existing tests all fed the bare-`Set` form and so could
    /// not see it.
    fn make_just_pools_filter_cbor(pool_ids: &[&[u8]]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).ok();
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(pool_ids.len() as u64).ok();
        for id in pool_ids {
            enc.bytes(id).ok();
        }
        buf
    }

    fn make_credential_filter_cbor(cred_hash: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(1).ok();
        enc.array(2).ok();
        enc.u8(0).ok(); // KeyHash
        enc.bytes(cred_hash).ok();
        buf
    }

    // ─── GetFilteredDelegations (tag 10) ──────────────────────────────

    #[test]
    fn test_filtered_delegations_no_filter() {
        use crate::node::n2c_query::types::StakeAddressSnapshot;
        let state = NodeStateSnapshot {
            stake_addresses: vec![
                StakeAddressSnapshot {
                    credential_hash: [0xAA; 28],
                    credential_type: 0,
                    delegated_pool: Some([1u8; 28]),
                    reward_balance: 1_000_000,
                    active_stake: 0,
                },
                StakeAddressSnapshot {
                    credential_hash: [0xBB; 28],
                    credential_type: 0,
                    delegated_pool: None,
                    reward_balance: 0,
                    active_stake: 0,
                },
            ],
            ..NodeStateSnapshot::default()
        };
        // `queryStakePoolDelegsAndRewards` is `restrictKeys creds` with no
        // `null` guard, so an explicitly empty set selects nothing. dugite
        // answered with every account until #963.
        let cbor = make_empty_set_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_filtered_delegations(&state, &mut dec) {
            QueryResult::StakeAddressInfo(addrs) => assert!(addrs.is_empty()),
            other => panic!("Expected StakeAddressInfo, got {other:?}"),
        }

        // No argument bytes at all is still tolerated as "no filter".
        let mut dec = minicbor::Decoder::new(&[]);
        match handle_filtered_delegations(&state, &mut dec) {
            QueryResult::StakeAddressInfo(addrs) => assert_eq!(addrs.len(), 2),
            other => panic!("Expected StakeAddressInfo, got {other:?}"),
        }

        // A malformed credential set must not degrade to "every account".
        let mut buf = Vec::new();
        minicbor::Encoder::new(&mut buf).u32(4).unwrap();
        let mut dec = minicbor::Decoder::new(&buf);
        assert!(matches!(
            handle_filtered_delegations(&state, &mut dec),
            QueryResult::Error(_)
        ));
    }

    #[test]
    fn test_filtered_delegations_filtered() {
        use crate::node::n2c_query::types::StakeAddressSnapshot;
        let state = NodeStateSnapshot {
            stake_addresses: vec![
                StakeAddressSnapshot {
                    credential_hash: [0xAA; 28],
                    credential_type: 0,
                    delegated_pool: Some([1u8; 28]),
                    reward_balance: 1_000_000,
                    active_stake: 0,
                },
                StakeAddressSnapshot {
                    credential_hash: [0xBB; 28],
                    credential_type: 0,
                    delegated_pool: None,
                    reward_balance: 0,
                    active_stake: 0,
                },
            ],
            ..NodeStateSnapshot::default()
        };
        let cbor = make_credential_filter_cbor(&[0xAA; 28]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_filtered_delegations(&state, &mut dec);
        match result {
            QueryResult::StakeAddressInfo(addrs) => {
                assert_eq!(addrs.len(), 1);
                assert_eq!(addrs[0].credential_hash, [0xAA; 28]);
                assert_eq!(addrs[0].reward_balance, 1_000_000);
            }
            _ => panic!("Expected StakeAddressInfo"),
        }
    }

    /// `Map.restrictKeys` over `Credential Staking`: the filter compares the
    /// discriminator as well as the hash, in both directions.
    fn typed_filter(
        account_type: u8,
        filter_type: u8,
    ) -> Vec<crate::node::n2c_query::types::StakeAddressSnapshot> {
        use crate::node::n2c_query::types::StakeAddressSnapshot;
        let state = NodeStateSnapshot {
            stake_addresses: vec![StakeAddressSnapshot {
                credential_hash: [0x5c; 28],
                credential_type: account_type,
                delegated_pool: Some([1u8; 28]),
                reward_balance: 9,
                active_stake: 0,
            }],
            ..NodeStateSnapshot::default()
        };
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(1).unwrap();
        enc.array(2).unwrap();
        enc.u8(filter_type).unwrap();
        enc.bytes(&[0x5c; 28]).unwrap();
        let mut dec = minicbor::Decoder::new(&buf);
        match handle_filtered_delegations(&state, &mut dec) {
            QueryResult::StakeAddressInfo(addrs) => addrs,
            other => panic!("Expected StakeAddressInfo, got {other:?}"),
        }
    }

    #[test]
    fn filtered_delegations_key_filter_does_not_select_script_account() {
        assert!(typed_filter(1, 0).is_empty());
        assert_eq!(typed_filter(1, 1).len(), 1);
    }

    #[test]
    fn filtered_delegations_script_filter_does_not_select_key_account() {
        assert!(typed_filter(0, 1).is_empty());
        assert_eq!(typed_filter(0, 0).len(), 1);
    }

    // ─── GetStakePools (tag 16) ────────────────────────────────────────

    #[test]
    fn test_stake_pools() {
        let state = make_state_with_pools();
        let result = handle_stake_pools(&state);
        match result {
            QueryResult::StakePools(pool_ids) => {
                assert_eq!(pool_ids.len(), 2);
                assert_eq!(pool_ids[0], vec![1u8; 28]);
                assert_eq!(pool_ids[1], vec![2u8; 28]);
            }
            _ => panic!("Expected StakePools"),
        }
    }

    #[test]
    fn test_stake_pools_empty() {
        let state = NodeStateSnapshot::default();
        let result = handle_stake_pools(&state);
        match result {
            QueryResult::StakePools(pool_ids) => assert!(pool_ids.is_empty()),
            _ => panic!("Expected StakePools"),
        }
    }

    // ─── #964: PoolDistr σ ──────────────────────────────────────────────
    //
    // `cardano-cli query leadership-schedule` is computed CLIENT-side; it takes
    // σ straight out of this query's answer. A wrong denominator here does not
    // show up as a malformed response, it shows up as an operator being told
    // their pool leads the wrong number of slots.

    /// `calculatePoolDistr'` sets `individualPoolStake = spssStakeRatio =
    /// spssStake / ssTotalActiveStake`. It does NOT rescale to circulation —
    /// that is `poolsByTotalStakeFraction` (tag 37), a different function.
    #[test]
    fn test_pool_distr2_ratio_is_over_active_stake_not_circulation() {
        use crate::node::n2c_query::encoding::encode_query_result;

        let state = make_state_with_pools();
        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let encoded = encode_query_result(&handle_pool_distr2(&state, &mut dec));

        // The reduced rational for pool 1 must be 600M/1000M = 3/5, not
        // 600M/54_000_000_000_000_000.
        let (num, den) = first_pool_distr_ratio(&encoded);
        assert_eq!(
            (num, den),
            (3, 5),
            "σ must be pool stake over the snapshot's total ACTIVE stake"
        );
    }

    /// The two queries answer with genuinely different ratios for the same
    /// pool, which is exactly why they must not share a code path.
    #[test]
    fn test_stake_distribution2_ratio_is_over_circulation() {
        use crate::node::n2c_query::encoding::encode_query_result;

        let state = make_state_with_pools();
        let encoded = encode_query_result(&handle_stake_distribution2(&state));
        let (num, den) = first_pool_distr_ratio(&encoded);
        // 600_000_000 / 54_000_000_000_000_000 reduced = 1 / 90_000_000.
        assert_eq!(
            (num, den),
            (1, 90_000_000),
            "tag 37 keeps the #905 circulation denominator"
        );
    }

    /// `pdTotalActiveStake` is the whole snapshot's total. Filtering to one
    /// pool must not renormalise σ to 1.
    #[test]
    fn test_pool_distr2_total_is_global_under_a_filter() {
        use crate::node::n2c_query::encoding::encode_query_result;

        let state = make_state_with_pools();
        let cbor = make_just_pools_filter_cbor(&[&[1u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_pool_distr2(&state, &mut dec);
        match &result {
            QueryResult::PoolDistr2 {
                pools,
                total_active_stake,
            } => {
                assert_eq!(pools.len(), 1);
                assert_eq!(*total_active_stake, 1_000_000_000);
            }
            other => panic!("Expected PoolDistr2, got {other:?}"),
        }
        let (num, den) = first_pool_distr_ratio(&encode_query_result(&result));
        assert_eq!(
            (num, den),
            (3, 5),
            "σ must not be renormalised by the filter"
        );
    }

    /// `guard (spssNumDelegators spss > 0)` — pools with no DELEGATORS are
    /// dropped; a pool with delegators and zero stake stays, at ratio 0.
    #[test]
    fn test_pool_distr2_drops_zero_delegator_pools_not_zero_stake_pools() {
        use crate::node::n2c_query::encoding::encode_query_result;

        let mut state = make_state_with_pools();
        state.pool_distr.push(PoolDistrEntry {
            pool_id: vec![3u8; 28],
            stake: 0,
            vrf_keyhash: vec![0u8; 32],
            delegator_count: 1, // has a delegator, no stake -> STAYS
            bls_key: None,
        });
        state.pool_distr.push(PoolDistrEntry {
            pool_id: vec![4u8; 28],
            stake: 999,
            vrf_keyhash: vec![0u8; 32],
            delegator_count: 0, // has stake, no delegators -> DROPPED
            bls_key: None,
        });

        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let encoded = encode_query_result(&handle_pool_distr2(&state, &mut dec));
        let ids = pool_distr_ids(&encoded);
        assert!(
            ids.contains(&vec![3u8; 28]),
            "a delegated pool with zero stake must remain, at ratio 0"
        );
        assert!(
            !ids.contains(&vec![4u8; 28]),
            "a pool with no delegators must be dropped"
        );
    }

    /// Skip the MsgResult/HFC wrappers and read the first pool's `tag(30)`
    /// rational out of a tag-36/37 response (`array(2)[map, total]`, each entry
    /// `array(3)[ratio, stake, vrf]`).
    fn first_pool_distr_ratio(encoded: &[u8]) -> (u64, u64) {
        let inner = crate::node::n2c_query::encoding::strip_wrappers_for_test(encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        dec.array().unwrap();
        dec.map().unwrap();
        dec.bytes().unwrap(); // pool id
        dec.array().unwrap(); // array(3)
        dec.tag().unwrap();
        dec.array().unwrap();
        (dec.u64().unwrap(), dec.u64().unwrap())
    }

    fn pool_distr_ids(encoded: &[u8]) -> Vec<Vec<u8>> {
        let inner = crate::node::n2c_query::encoding::strip_wrappers_for_test(encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        dec.array().unwrap();
        let n = dec.map().unwrap().unwrap();
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(dec.bytes().unwrap().to_vec());
            dec.skip().unwrap(); // the IndividualPoolStake
        }
        out
    }

    // ─── #963: the pool-id filter argument ──────────────────────────────
    //
    // The filter was not merely wrong, it was *inert*: `parse_pool_id_set`
    // degraded to an empty vector on every failure path and every caller read
    // an empty vector as "all pools", so asking for pool A returned A and B.
    // These tests drive the exact bytes `cardano-cli` emits.

    /// The live shape: `toCBOR (Just (Set.singleton poolid))`. A one-element
    /// filter must produce a one-element answer.
    #[test]
    fn test_pool_state_just_single_pool_filters_to_that_pool() {
        let mut state = make_state_with_pools();
        state.pending_retirements = vec![(vec![2u8; 28], 150)];
        // Each pool's own deposit; the handler reads it from here, not from `pool_deposit`.
        state.pool_deposit_entries =
            vec![(vec![1u8; 28], 500_000_000), (vec![2u8; 28], 500_000_000)];
        let cbor = make_just_pools_filter_cbor(&[&[1u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_pool_state(&state, &mut dec) {
            QueryResult::PoolState {
                pool_params,
                retiring,
                deposits,
                ..
            } => {
                assert_eq!(pool_params.len(), 1, "asked for one pool, got a superset");
                assert_eq!(pool_params[0].pool_id, vec![1u8; 28]);
                // pool 2's pending retirement must not leak through either.
                assert!(retiring.is_empty());
                assert_eq!(deposits.len(), 1);
            }
            other => panic!("Expected PoolState, got {other:?}"),
        }
    }

    /// Same for tag 20 — the other query #963 reproduced on the wire.
    #[test]
    fn test_stake_snapshots_just_single_pool_filters_to_that_pool() {
        let state = make_stake_snapshots_state();
        let cbor = make_just_pools_filter_cbor(&[&[2u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_stake_snapshots(&state, &mut dec) {
            QueryResult::StakeSnapshots(ss) => {
                assert_eq!(ss.pools.len(), 1, "asked for one pool, got a superset");
                assert_eq!(ss.pools[0].pool_id, vec![2u8; 28]);
            }
            other => panic!("Expected StakeSnapshots, got {other:?}"),
        }
    }

    /// Asking for a *different* pool must produce a different answer. Under the
    /// #963 defect the two responses were byte-identical, which is what made
    /// the filter provably inert rather than merely mis-applied.
    #[test]
    fn test_pool_state_different_filters_give_different_answers() {
        let state = make_state_with_pools();

        let a = make_just_pools_filter_cbor(&[&[1u8; 28]]);
        let b = make_just_pools_filter_cbor(&[&[2u8; 28]]);
        let mut da = minicbor::Decoder::new(&a);
        let mut db = minicbor::Decoder::new(&b);

        let ids = |r: QueryResult| match r {
            QueryResult::PoolState { pool_params, .. } => pool_params
                .into_iter()
                .map(|p| p.pool_id)
                .collect::<Vec<_>>(),
            other => panic!("Expected PoolState, got {other:?}"),
        };

        assert_eq!(ids(handle_pool_state(&state, &mut da)), vec![vec![1u8; 28]]);
        assert_eq!(ids(handle_pool_state(&state, &mut db)), vec![vec![2u8; 28]]);
    }

    /// A `Maybe`-carrying tag takes the wrapper.
    #[test]
    fn test_all_optional_arg_queries_accept_the_maybe_wrapper() {
        let state = make_state_with_pools();
        let just_one = make_just_pools_filter_cbor(&[&[1u8; 28]]);
        let nothing = make_nothing_filter_cbor();

        let mut d = minicbor::Decoder::new(&just_one);
        match handle_pool_distr2(&state, &mut d) {
            QueryResult::PoolDistr2 { pools, .. } => assert_eq!(pools.len(), 1),
            other => panic!("tag 36: {other:?}"),
        }

        let mut d = minicbor::Decoder::new(&nothing);
        match handle_pool_distr2(&state, &mut d) {
            QueryResult::PoolDistr2 { pools, .. } => assert_eq!(pools.len(), 2),
            other => panic!("tag 36 Nothing: {other:?}"),
        }
    }

    /// The multi-element `Just` form.
    #[test]
    fn test_just_multiple_pools_filters_to_exactly_those() {
        let state = make_state_with_pools();
        let cbor = make_just_pools_filter_cbor(&[&[1u8; 28], &[2u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_pool_state(&state, &mut dec) {
            QueryResult::PoolState { pool_params, .. } => assert_eq!(pool_params.len(), 2),
            other => panic!("Expected PoolState, got {other:?}"),
        }
    }

    /// A malformed argument must answer with an error, never with a superset.
    /// This is the actual severity of #963: the filter failed **open**, so a
    /// parse failure was indistinguishable from "give me everything".
    #[test]
    fn test_malformed_filter_argument_errors_rather_than_returning_all_pools() {
        let state = make_state_with_pools();

        // A bare integer where the argument should be.
        let mut cbor = Vec::new();
        minicbor::Encoder::new(&mut cbor).u32(7).unwrap();
        let mut dec = minicbor::Decoder::new(&cbor);
        assert!(
            matches!(handle_pool_state(&state, &mut dec), QueryResult::Error(_)),
            "malformed argument must not answer with every pool"
        );

        // A `Maybe` wrapper of an impossible length.
        let mut cbor = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut cbor);
        enc.array(3).unwrap();
        enc.u32(1).unwrap();
        enc.u32(2).unwrap();
        enc.u32(3).unwrap();
        let mut dec = minicbor::Decoder::new(&cbor);
        assert!(matches!(
            handle_stake_snapshots(&state, &mut dec),
            QueryResult::Error(_)
        ));

        // The wrong set tag.
        let mut cbor = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut cbor);
        enc.array(1).unwrap();
        enc.tag(minicbor::data::Tag::new(259)).unwrap();
        enc.array(1).unwrap();
        enc.bytes(&[1u8; 28]).unwrap();
        let mut dec = minicbor::Decoder::new(&cbor);
        assert!(matches!(
            handle_pool_distr2(&state, &mut dec),
            QueryResult::Error(_)
        ));

        // A set element that is not a 28-byte pool key hash. Silently keeping a
        // hash that can never match would report "no such pool" for a pool that
        // exists — the same quiet wrong answer in the other direction.
        let mut cbor = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut cbor);
        enc.array(1).unwrap();
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(1).unwrap();
        enc.bytes(&[1u8; 32]).unwrap();
        let mut dec = minicbor::Decoder::new(&cbor);
        assert!(matches!(
            handle_pool_distr2(&state, &mut dec),
            QueryResult::Error(_)
        ));
    }

    /// tag 30 is the one pool-id query whose Haskell handler *does* guard on
    /// `null keys`, so its empty set means everything. Pinned so the two rules
    /// cannot be collapsed into one by a later refactor.
    #[test]
    fn test_spo_stake_distr_empty_set_means_all_pools_unlike_tag_17() {
        let state = make_state_with_pools();

        let cbor = make_empty_set_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_spo_stake_distr(&state, &mut dec) {
            QueryResult::SPOStakeDistr(e) => {
                assert_eq!(e.len(), 2, "querySPOStakeDistr: null keys")
            }
            other => panic!("Expected SPOStakeDistr, got {other:?}"),
        }

        let cbor = make_empty_set_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_stake_pool_params(&state, &mut dec) {
            QueryResult::PoolParams(p) => {
                assert!(p.is_empty(), "queryPoolParameters: restrictKeys")
            }
            other => panic!("Expected PoolParams, got {other:?}"),
        }
    }

    // ─── GetStakePoolParams (tag 17) ──────────────────────────────────

    /// `queryPoolParameters` is `Map.restrictKeys pools poolKeys` with no `null`
    /// guard, so an empty set selects nothing. dugite answered with every pool
    /// until #963.
    #[test]
    fn test_stake_pool_params_empty_set_selects_no_pools() {
        let state = make_state_with_pools();
        let cbor = make_empty_set_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_stake_pool_params(&state, &mut dec);
        match result {
            QueryResult::PoolParams(params) => assert!(params.is_empty()),
            _ => panic!("Expected PoolParams"),
        }
    }

    /// Tag 17 has no `Maybe`, so "no argument at all" is not a shape any client
    /// sends; dugite tolerates it as "no filter" rather than erroring.
    #[test]
    fn test_stake_pool_params_absent_argument_returns_all_pools() {
        let state = make_state_with_pools();
        let mut dec = minicbor::Decoder::new(&[]);
        let result = handle_stake_pool_params(&state, &mut dec);
        match result {
            QueryResult::PoolParams(params) => assert_eq!(params.len(), 2),
            _ => panic!("Expected PoolParams"),
        }
    }

    #[test]
    fn test_stake_pool_params_filtered() {
        let state = make_state_with_pools();
        let cbor = make_pool_filter_cbor(&[1u8; 28]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_stake_pool_params(&state, &mut dec);
        match result {
            QueryResult::PoolParams(params) => {
                assert_eq!(params.len(), 1);
                assert_eq!(params[0].pool_id, vec![1u8; 28]);
                assert_eq!(params[0].cost, 340_000_000);
            }
            _ => panic!("Expected PoolParams"),
        }
    }

    // ─── GetPoolState (tag 19) ──────────────────────────────────────────

    #[test]
    fn test_pool_state_no_filter() {
        let mut state = make_state_with_pools();
        state.pending_retirements = vec![(vec![2u8; 28], 150)];
        // Each pool's own deposit; the handler reads it from here, not from `pool_deposit`.
        state.pool_deposit_entries =
            vec![(vec![1u8; 28], 500_000_000), (vec![2u8; 28], 500_000_000)];
        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_pool_state(&state, &mut dec);
        match result {
            QueryResult::PoolState {
                pool_params,
                future_pool_params,
                retiring,
                deposits,
            } => {
                assert_eq!(pool_params.len(), 2);
                assert!(future_pool_params.is_empty());
                assert_eq!(retiring.len(), 1);
                assert_eq!(retiring[0].0, vec![2u8; 28]);
                assert_eq!(retiring[0].1, 150);
                assert_eq!(deposits.len(), 2);
                assert!(deposits.iter().all(|(_, d)| *d == 500_000_000));
            }
            _ => panic!("Expected PoolState"),
        }
    }

    /// A registered pool with no stored deposit is corrupt state. It reads as 0, the value the
    /// debug ledger-state dump and startup's deposit repair use, never as today's
    /// `ppPoolDeposit`, which would invent a deposit the ledger does not hold.
    #[test]
    fn test_pool_state_missing_own_deposit_reads_zero_not_the_current_parameter() {
        let mut state = make_state_with_pools();
        state.pool_deposit = 500_000_000;
        state.pool_deposit_entries = vec![(vec![1u8; 28], 400_000_000)];
        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let QueryResult::PoolState { mut deposits, .. } = handle_pool_state(&state, &mut dec)
        else {
            panic!("Expected PoolState");
        };
        deposits.sort();
        assert_eq!(
            deposits,
            vec![(vec![1u8; 28], 400_000_000), (vec![2u8; 28], 0)]
        );
    }

    #[test]
    fn test_pool_state_filtered() {
        let mut state = make_state_with_pools();
        state.pending_retirements = vec![(vec![1u8; 28], 150), (vec![2u8; 28], 150)];
        let cbor = make_just_pools_filter_cbor(&[&[1u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_pool_state(&state, &mut dec);
        match result {
            QueryResult::PoolState {
                pool_params,
                retiring,
                deposits,
                ..
            } => {
                assert_eq!(pool_params.len(), 1);
                assert_eq!(pool_params[0].pool_id, vec![1u8; 28]);
                // Only pool 1 retirement should be included
                assert_eq!(retiring.len(), 1);
                assert_eq!(retiring[0].0, vec![1u8; 28]);
                assert_eq!(deposits.len(), 1);
            }
            _ => panic!("Expected PoolState"),
        }
    }

    // ─── GetStakeSnapshots (tag 20) ────────────────────────────────────

    fn make_stake_snapshots_state() -> NodeStateSnapshot {
        use crate::node::n2c_query::types::{PoolStakeSnapshotEntry, StakeSnapshotsResult};
        NodeStateSnapshot {
            stake_snapshots: StakeSnapshotsResult {
                pools: vec![
                    PoolStakeSnapshotEntry {
                        pool_id: vec![1u8; 28],
                        mark_stake: 100,
                        set_stake: 200,
                        go_stake: 300,
                    },
                    PoolStakeSnapshotEntry {
                        pool_id: vec![2u8; 28],
                        mark_stake: 1_000,
                        set_stake: 2_000,
                        go_stake: 3_000,
                    },
                ],
                total_mark_stake: 10_100,
                total_set_stake: 20_200,
                total_go_stake: 30_300,
            },
            ..NodeStateSnapshot::default()
        }
    }

    /// `Nothing` — every pool.
    #[test]
    fn test_stake_snapshots_nothing_returns_all_pools() {
        let state = make_stake_snapshots_state();
        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_stake_snapshots(&state, &mut dec);
        match result {
            QueryResult::StakeSnapshots(ss) => {
                assert_eq!(ss.pools.len(), 2);
                assert_eq!(ss.total_mark_stake, 10_100);
                assert_eq!(ss.total_set_stake, 20_200);
                assert_eq!(ss.total_go_stake, 30_300);
            }
            _ => panic!("Expected StakeSnapshots"),
        }
    }

    /// `Just mempty` — no pools. `queryStakeSnapshots` takes `poolIds = ids`
    /// straight from the `Just`, and `Map.fromSet f mempty` is empty. The
    /// totals stay global either way.
    #[test]
    fn test_stake_snapshots_empty_set_selects_no_pools() {
        let state = make_stake_snapshots_state();
        let cbor = make_just_pools_filter_cbor(&[]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_stake_snapshots(&state, &mut dec);
        match result {
            QueryResult::StakeSnapshots(ss) => {
                assert!(ss.pools.is_empty());
                assert_eq!(ss.total_mark_stake, 10_100);
            }
            _ => panic!("Expected StakeSnapshots"),
        }
    }

    #[test]
    fn test_stake_snapshots_filter_single_pool() {
        let state = make_stake_snapshots_state();
        let cbor = make_just_pools_filter_cbor(&[&[2u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_stake_snapshots(&state, &mut dec);
        match result {
            QueryResult::StakeSnapshots(ss) => {
                assert_eq!(ss.pools.len(), 1);
                assert_eq!(ss.pools[0].pool_id, vec![2u8; 28]);
                assert_eq!(ss.pools[0].mark_stake, 1_000);
                // Totals are global even when filtered (matches Haskell semantics)
                assert_eq!(ss.total_mark_stake, 10_100);
                assert_eq!(ss.total_set_stake, 20_200);
                assert_eq!(ss.total_go_stake, 30_300);
            }
            _ => panic!("Expected StakeSnapshots"),
        }
    }

    /// Feed the full Shelley inner query body `[20, [tag(258) [hash1, hash2]]]`
    /// through the same parsing the dispatcher would apply — verifies that the
    /// argument is consumed correctly and filtering hits the expected pool set.
    #[test]
    fn test_stake_snapshots_parses_tagged_set_from_query_body() {
        let state = make_stake_snapshots_state();

        // Build the inner Shelley query body: [20, [tag(258) [p1, p2]]]
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(20).unwrap();
        enc.array(1).unwrap(); // Just
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(2).unwrap();
        enc.bytes(&[1u8; 28]).unwrap();
        enc.bytes(&[2u8; 28]).unwrap();

        // Dispatcher would peel the outer array and read the tag u32 first.
        let mut dec = minicbor::Decoder::new(&buf);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u32().unwrap(), 20);
        // Handler receives the decoder positioned at the argument set.
        let result = handle_stake_snapshots(&state, &mut dec);
        match result {
            QueryResult::StakeSnapshots(ss) => {
                assert_eq!(ss.pools.len(), 2);
                assert_eq!(ss.pools[0].pool_id, vec![1u8; 28]);
                assert_eq!(ss.pools[1].pool_id, vec![2u8; 28]);
            }
            _ => panic!("Expected StakeSnapshots"),
        }
    }

    /// Three pools: one with stake, one whose delegators hold none, and (asked for only) one
    /// that is in no snapshot.
    fn stake_snapshots_at(pv: u64, cbor: &[u8]) -> Vec<(Vec<u8>, u64, u64, u64)> {
        let mut state = make_stake_snapshots_state();
        state.protocol_params.protocol_version_major = pv;
        state.stake_snapshots.pools[0].mark_stake = 0;
        state.stake_snapshots.pools[0].set_stake = 0;
        state.stake_snapshots.pools[0].go_stake = 0;
        let mut dec = minicbor::Decoder::new(cbor);
        match handle_stake_snapshots(&state, &mut dec) {
            QueryResult::StakeSnapshots(ss) => {
                // The totals do not depend on the filter or the version.
                assert_eq!(
                    (ss.total_mark_stake, ss.total_set_stake, ss.total_go_stake),
                    (10_100, 20_200, 30_300)
                );
                ss.pools
                    .into_iter()
                    .map(|p| (p.pool_id, p.mark_stake, p.set_stake, p.go_stake))
                    .collect()
            }
            other => panic!("Expected StakeSnapshots, got {other:?}"),
        }
    }

    /// `queryStakeSnapshots` (cardano-ledger rev 8af7a3a915a2,
    /// `Cardano/Ledger/Api/State/Query.hs` L655-712):
    ///
    /// ```haskell
    /// ssStakeSnapshots =
    ///   if version < natVersion @11
    ///     then Map.fromSet mkStakeSnapshot poolIds
    ///     else Map.mapMaybe id $ Map.fromSet mkStakeSnapshotMaybe poolIds
    /// ```
    ///
    /// `mkStakeSnapshot` is total (`maybe mempty ..`), `mkStakeSnapshotMaybe` guards on
    /// `fold [markPoolStake, setPoolStake, goPoolStake] > Just mempty`.
    #[test]
    fn stake_snapshots_answer_a_requested_pool_without_stake_only_below_pv11() {
        let asked = make_just_pools_filter_cbor(&[&[1u8; 28], &[2u8; 28], &[0xFFu8; 28]]);
        let with_stake = (vec![2u8; 28], 1_000, 2_000, 3_000);
        for pv in [9, 10] {
            assert_eq!(
                stake_snapshots_at(pv, &asked),
                vec![
                    (vec![1u8; 28], 0, 0, 0),
                    with_stake.clone(),
                    (vec![0xFFu8; 28], 0, 0, 0),
                ],
                "pv {pv}"
            );
        }
        for pv in [11, 12] {
            assert_eq!(
                stake_snapshots_at(pv, &asked),
                vec![with_stake.clone()],
                "pv {pv}"
            );
        }
    }

    /// `Nothing`: `(> 0) . spssNumDelegators` below 11, `(> mempty) . spssStake` from 11 on.
    #[test]
    fn stake_snapshots_of_all_pools_leave_out_pools_without_stake_from_pv11() {
        let all = make_nothing_filter_cbor();
        let with_stake = (vec![2u8; 28], 1_000, 2_000, 3_000);
        assert_eq!(
            stake_snapshots_at(10, &all),
            vec![(vec![1u8; 28], 0, 0, 0), with_stake.clone()]
        );
        assert_eq!(stake_snapshots_at(11, &all), vec![with_stake]);
    }

    /// Stake in any one of the three snapshots is enough from protocol version 11 on.
    #[test]
    fn stake_snapshots_keep_a_pool_with_stake_in_one_snapshot_at_pv11() {
        for which in 0..3 {
            let mut state = make_stake_snapshots_state();
            state.protocol_params.protocol_version_major = 11;
            let entry = &mut state.stake_snapshots.pools[0];
            entry.mark_stake = u64::from(which == 0);
            entry.set_stake = u64::from(which == 1);
            entry.go_stake = u64::from(which == 2);
            let cbor = make_just_pools_filter_cbor(&[&[1u8; 28]]);
            let mut dec = minicbor::Decoder::new(&cbor);
            match handle_stake_snapshots(&state, &mut dec) {
                QueryResult::StakeSnapshots(ss) => assert_eq!(ss.pools.len(), 1, "{which}"),
                other => panic!("Expected StakeSnapshots, got {other:?}"),
            }
        }
    }

    // ─── GetStakeDelegDeposits (tag 22) ─────────────────────────────────

    #[test]
    fn test_stake_deleg_deposits_no_filter() {
        use crate::node::n2c_query::types::StakeDelegDepositEntry;
        let state = NodeStateSnapshot {
            stake_deleg_deposits: vec![
                StakeDelegDepositEntry {
                    credential_hash: [0xAA; 28],
                    credential_type: 0,
                    deposit: 2_000_000,
                },
                StakeDelegDepositEntry {
                    credential_hash: [0xBB; 28],
                    credential_type: 1,
                    deposit: 2_000_000,
                },
            ],
            ..NodeStateSnapshot::default()
        };
        // Upstream iterates the *requested* set (`Set.foldl' lookupInsert
        // Map.empty stakeCreds`), so an empty set yields an empty map.
        let cbor = make_empty_set_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        match handle_stake_deleg_deposits(&state, &mut dec) {
            QueryResult::StakeDelegDeposits(deps) => assert!(deps.is_empty()),
            other => panic!("Expected StakeDelegDeposits, got {other:?}"),
        }

        let mut dec = minicbor::Decoder::new(&[]);
        match handle_stake_deleg_deposits(&state, &mut dec) {
            QueryResult::StakeDelegDeposits(deps) => assert_eq!(deps.len(), 2),
            other => panic!("Expected StakeDelegDeposits, got {other:?}"),
        }
    }

    #[test]
    fn test_stake_deleg_deposits_filtered() {
        use crate::node::n2c_query::types::StakeDelegDepositEntry;
        let state = NodeStateSnapshot {
            stake_deleg_deposits: vec![
                StakeDelegDepositEntry {
                    credential_hash: [0xAA; 28],
                    credential_type: 0,
                    deposit: 2_000_000,
                },
                StakeDelegDepositEntry {
                    credential_hash: [0xBB; 28],
                    credential_type: 0,
                    deposit: 2_000_000,
                },
            ],
            ..NodeStateSnapshot::default()
        };
        let cbor = make_credential_filter_cbor(&[0xBB; 28]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_stake_deleg_deposits(&state, &mut dec);
        match result {
            QueryResult::StakeDelegDeposits(deps) => {
                assert_eq!(deps.len(), 1);
                assert_eq!(deps[0].credential_hash, [0xBB; 28]);
            }
            _ => panic!("Expected StakeDelegDeposits"),
        }
    }

    // ─── GetStakeDistribution2 (tag 37) / GetPoolDistr2 (tag 36) ──────

    #[test]
    fn test_stake_distribution2() {
        let state = make_state_with_pools();
        let result = handle_stake_distribution2(&state);
        match result {
            QueryResult::StakeDistribution2 {
                pools,
                total_active_stake,
            } => {
                assert_eq!(pools.len(), 2);
                assert_eq!(total_active_stake, 1_000_000_000);
            }
            _ => panic!("Expected StakeDistribution2"),
        }
    }

    #[test]
    fn test_stake_distribution2_empty() {
        let state = NodeStateSnapshot::default();
        let result = handle_stake_distribution2(&state);
        match result {
            QueryResult::StakeDistribution2 {
                pools,
                total_active_stake,
            } => {
                assert!(pools.is_empty());
                assert_eq!(total_active_stake, 1); // NonZero
            }
            _ => panic!("Expected StakeDistribution2"),
        }
    }

    #[test]
    fn test_pool_distr2_no_filter() {
        let state = make_state_with_pools();
        let cbor = make_nothing_filter_cbor();
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_pool_distr2(&state, &mut dec);
        match result {
            QueryResult::PoolDistr2 {
                pools,
                total_active_stake,
            } => {
                assert_eq!(pools.len(), 2);
                assert_eq!(total_active_stake, 1_000_000_000);
            }
            _ => panic!("Expected PoolDistr2"),
        }
    }

    #[test]
    fn test_pool_distr2_filtered() {
        let state = make_state_with_pools();
        let cbor = make_just_pools_filter_cbor(&[&[2u8; 28]]);
        let mut dec = minicbor::Decoder::new(&cbor);
        let result = handle_pool_distr2(&state, &mut dec);
        match result {
            QueryResult::PoolDistr2 {
                pools,
                total_active_stake,
            } => {
                assert_eq!(pools.len(), 1);
                assert_eq!(pools[0].pool_id, vec![2u8; 28]);
                // total_active_stake is sum of ALL pools, not filtered
                assert_eq!(total_active_stake, 1_000_000_000);
            }
            _ => panic!("Expected PoolDistr2"),
        }
    }

    /// The vote delegation of the reward account decides. The owner and the operator (whose hash
    /// is the pool's) delegate too, each to something else, so an answer taken from them is wrong.
    #[test]
    fn test_pool_default_vote_with_delegations() {
        use crate::node::n2c_query::types::VoteDelegateeEntry;
        const KEY: u8 = 0;
        const SCRIPT: u8 = 1;
        const NO: u8 = 0;
        const ABSTAIN: u8 = 1;
        const NO_CONFIDENCE: u8 = 2;
        let delegation = |credential_type, hash, drep_type: u8| VoteDelegateeEntry {
            credential_hash: [hash; 28],
            credential_type,
            drep_type,
            drep_hash: (drep_type < 2).then_some([30u8; 28]),
        };
        let vote = |state: &NodeStateSnapshot, pool: u8| {
            let argument =
                minicbor::to_vec(minicbor::bytes::ByteVec::from(vec![pool; 28])).unwrap();
            match handle_pool_default_vote(state, &mut minicbor::Decoder::new(&argument)) {
                QueryResult::StakePoolDefaultVote(vote) => vote,
                other => panic!("Expected StakePoolDefaultVote, got {other:?}"),
            }
        };

        // Pool 1: owner 10, reward account 50.
        for (header, account, other) in [
            (0xe0, KEY, SCRIPT),
            (0xe1, KEY, SCRIPT),
            (0xf0, SCRIPT, KEY),
            (0xf1, SCRIPT, KEY),
        ] {
            for (drep_type, wanted) in [
                (Some(0), NO),
                (Some(1), NO),
                (Some(2), ABSTAIN),
                (Some(3), NO_CONFIDENCE),
                // Not registered, or registered without a vote delegation.
                (None, NO),
            ] {
                // What the others delegate to gives another answer than the one wanted.
                for decoy in [2, 3] {
                    if decoy - 1 == wanted {
                        continue;
                    }
                    let mut state = make_state_with_pools();
                    let pool = &mut state.pool_params_entries[0];
                    pool.owners = vec![vec![10; 28]];
                    pool.reward_account = [vec![header], vec![50; 28]].concat();
                    state.vote_delegatees = vec![
                        delegation(KEY, 10, decoy),
                        delegation(KEY, 1, decoy),
                        delegation(other, 50, decoy),
                    ];
                    let own = drep_type.map(|drep_type| delegation(account, 50, drep_type));
                    state.vote_delegatees.extend(own);
                    let case = format!("header {header:#x}, DRep {drep_type:?}, decoy {decoy}");
                    assert_eq!(vote(&state, 1), wanted, "{case}");
                    assert_eq!(vote(&state, 0xff), NO, "unknown pool, {case}");
                }
            }
        }
    }

    // ─── The sets read with `fromCBOR` ──────────────────────────────────

    /// What a client gets for a message `MsgQuery [3, ..]`, over a socket from the node's own
    /// query server: the reply, or why the server ended the connection.
    fn conway_answer(message: &[u8]) -> Result<Vec<u8>, String> {
        let mut handler = crate::node::n2c_query::QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            era: 6,
            ..NodeStateSnapshot::default()
        });
        crate::node::local_query_tests::ask_the_server(handler, message)
    }

    /// Requests that cardano-cli 11.7.0.0 (git rev 206291115d, of cardano-node 11.2.4) and
    /// `dugite-cli` sent to a responder that recorded them, on 2026-12-23. The ids were given
    /// in descending order and one of them twice.
    ///
    /// No request of cardano-cli has tag 17: its `query pool-params` sends tag 19, and nothing
    /// in cardano-cli 11.7.0.0 uses cardano-api's `queryStakePoolParameters`.
    #[test]
    fn the_sets_the_command_line_clients_send_are_accepted() {
        let conway = "82038200820082068209";
        let one = "11".repeat(28);
        let two = "22".repeat(28);
        let pools = format!("d9010282581c{one}581c{two}");
        // Script credentials come before key credentials.
        let credentials = format!("d90102848201581c{one}8201581c{two}8200581c{one}8200581c{two}");
        let cardano_cli = [
            // query pool-state, query pool-params
            format!("{conway}821381{pools}"),
            format!("{conway}821380"),
            // query stake-snapshot
            format!("{conway}821481{pools}"),
            format!("{conway}821480"),
            // query stake-address-info
            format!("82038200820082068216d90102818200581c{one}"),
            format!("82038200820082068216d90102818201581c{one}"),
            // query drep-state
            format!("8203820082008206821819{credentials}"),
            "8203820082008206821819d9010280".to_string(),
            // query leadership-schedule --current
            format!("{conway}82182481d9010281581c{one}"),
        ];
        let dugite_cli = [
            format!("82038200820082068211{pools}"),
            format!("8203820082008206821381{pools}"),
            "8203820082008206821380".to_string(),
            format!("8203820082008206821481{pools}"),
            "8203820082008206821480".to_string(),
            format!("82038200820082068216d90102818200581c{one}"),
            format!("82038200820082068216d90102818201581c{one}"),
            "8203820082008206821819d9010280".to_string(),
            format!("820382008200820682182481d9010281581c{one}"),
        ];
        for request in cardano_cli.iter().chain(&dugite_cli) {
            let answer = conway_answer(&hex::decode(request).unwrap());
            assert!(answer.is_ok(), "{request}: {answer:?}");
        }
    }

    /// `decodeSetSkel` and `decodeMaybe` (cardano-binary 1.9.1.0 `Cardano/Binary/FromCBOR.hs`
    /// L550-575 and L445-453): the tag 258, a definite length, strictly ascending elements in
    /// their Haskell `Ord`, and the wrapper where the argument is a `Maybe`.
    #[test]
    fn a_set_that_cardano_node_refuses_is_refused() {
        let pool = |byte: u8| [&[0x58, 0x1c][..], &[byte; 28]].concat();
        let credential = |kind: u8, byte: u8| [&[0x82, kind][..], &pool(byte)].concat();
        let pools = [pool(1), pool(2)];
        // `data Credential = ScriptHashObj | KeyHashObj`: the script comes first, whatever the
        // hashes and the wire's tags are.
        let credentials = [credential(1, 2), credential(0, 1)];
        for (tag, optional, [low, high]) in [
            (17u8, false, &pools),
            (19, true, &pools),
            (20, true, &pools),
            (22, false, &credentials),
            (25, false, &credentials),
            (36, true, &pools),
        ] {
            let refusal = |argument: &[&[u8]]| {
                let query = [&[0x82, 0x18, tag][..], &argument.concat()].concat();
                let direct = [&[0x82, 3, 0x82, 0, 0x82, 0, 0x82, 6][..], &query].concat();
                let in_get_cbor =
                    [&[0x82, 3, 0x82, 0, 0x82, 0, 0x82, 6, 0x82, 9][..], &query].concat();
                let [direct, in_get_cbor] =
                    [direct, in_get_cbor].map(|message| conway_answer(&message).err());
                assert_eq!(direct.is_some(), in_get_cbor.is_some(), "tag {tag}");
                direct
            };
            let just: &[u8] = if optional { &[0x81] } else { &[] };
            let set = &[0xd9, 0x01, 0x02][..];

            for good in [
                vec![just, set, &[0x80]],
                vec![just, set, &[0x81], high],
                vec![just, set, &[0x82], low, high],
            ] {
                assert_eq!(refusal(&good), None, "tag {tag}: {good:02x?}");
            }
            for (bad, why) in [
                (vec![just, &[0x82], low, high], "expected set tag 258"),
                (
                    vec![just, &[0xd9, 0x01, 0x03, 0x82], low, high],
                    "expected set tag 258",
                ),
                (
                    vec![just, set, &[0x9f], low, high, &[0xff]],
                    "indefinite-length set",
                ),
                (vec![just, set, &[0x82], high, low], "strictly ascending"),
                (vec![just, set, &[0x82], low, low], "strictly ascending"),
            ] {
                let reason = refusal(&bad).unwrap_or_else(|| panic!("tag {tag}: {why}"));
                assert!(reason.contains(why), "tag {tag}: {reason}");
            }
            if optional {
                assert_eq!(refusal(&[&[0x80]]), None, "tag {tag}: Nothing");
                for (bad, why) in [
                    (vec![set, &[0x82], low, high], "expected Maybe wrapper"),
                    (
                        vec![&[0x9f][..], set, &[0x82], low, high, &[0xff]],
                        "indefinite-length Maybe",
                    ),
                ] {
                    let reason = refusal(&bad).unwrap_or_else(|| panic!("tag {tag}: {why}"));
                    assert!(reason.contains(why), "tag {tag}: {reason}");
                }
            }
        }
    }
}
