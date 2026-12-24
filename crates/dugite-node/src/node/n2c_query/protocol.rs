//! Protocol parameter, genesis, and reward query handlers (tags 2, 3, 4, 5, 8, 11, 12, 13, 14, 29).

use num_bigint::BigInt;
use tracing::{debug, warn};

use super::encoding::cmp_non_myopic_key;
use super::filter::{err, FilterArgError, OnEmptySet};
use crate::node::n2c_query::types::{
    GenesisConfigSnapshot, NodeStateSnapshot, NonMyopicKey, NonMyopicRewardEntry, QueryResult,
    ShelleyBasedEra, ShelleyPParamsSnapshot,
};

// ---------------------------------------------------------------------------
// Exact rational arithmetic (mirrors the Rat struct in dugite-ledger rewards)
// ---------------------------------------------------------------------------

/// Arbitrary-precision rational for exact non-myopic reward calculations.
///
/// Mirrors `dugite_ledger::state::rewards::Rat` so that this crate does not
/// need to depend on dugite-ledger.  All BigInt arithmetic eliminates any
/// overflow risk at mainnet-scale stake values (36 T lovelace denominators).
#[derive(Clone)]
struct Rat {
    n: BigInt,
    d: BigInt,
}

impl Rat {
    fn new(n: impl Into<BigInt>, d: impl Into<BigInt>) -> Self {
        let d = d.into();
        let n = n.into();
        if d == BigInt::from(0) {
            return Rat {
                n: BigInt::from(0),
                d: BigInt::from(1),
            };
        }
        let g = {
            // Euclidean GCD
            let (mut a, mut b) = (
                if n < BigInt::from(0) {
                    -n.clone()
                } else {
                    n.clone()
                },
                if d < BigInt::from(0) {
                    -d.clone()
                } else {
                    d.clone()
                },
            );
            while b != BigInt::from(0) {
                let t = b.clone();
                b = &a % &t;
                a = t;
            }
            if a == BigInt::from(0) {
                BigInt::from(1)
            } else {
                a
            }
        };
        let (n, d) = (&n / &g, &d / &g);
        // Normalize: denominator always positive
        if d < BigInt::from(0) {
            Rat { n: -n, d: -d }
        } else {
            Rat { n, d }
        }
    }

    fn from_u64(n: u64, d: u64) -> Self {
        Rat::new(BigInt::from(n), BigInt::from(d))
    }

    fn add(&self, other: &Rat) -> Rat {
        Rat::new(&self.n * &other.d + &other.n * &self.d, &self.d * &other.d)
    }

    fn sub(&self, other: &Rat) -> Rat {
        Rat::new(&self.n * &other.d - &other.n * &self.d, &self.d * &other.d)
    }

    fn mul(&self, other: &Rat) -> Rat {
        Rat::new(&self.n * &other.n, &self.d * &other.d)
    }

    fn div(&self, other: &Rat) -> Rat {
        if other.n == BigInt::from(0) {
            return Rat::new(0u64, 1u64);
        }
        Rat::new(&self.n * &other.d, &self.d * &other.n)
    }

    fn min_rat(&self, other: &Rat) -> Rat {
        // a/b <= c/d iff a*d <= c*b (b,d > 0)
        if &self.n * &other.d <= &other.n * &self.d {
            self.clone()
        } else {
            other.clone()
        }
    }

    fn floor_u64(&self) -> u64 {
        if self.d == BigInt::from(0) || self.n <= BigInt::from(0) {
            return 0;
        }
        let result = &self.n / &self.d;
        u64::try_from(result).unwrap_or(u64::MAX)
    }
}

// ---------------------------------------------------------------------------
// maxPool' formula
//
// Haskell reference (cardano-ledger-shelley/Cardano/Ledger/Shelley/Rewards.hs):
//
//   maxPool' a0 n0 r sigma p =
//     let z0  = 1 / fromIntegral n0
//         s'  = min p z0
//         s'' = min sigma z0
//     in (r / (1 + a0)) * (s'' + (s' * a0 * (s'' - (s' * (z0 - s'') / z0))) / z0)
//
// Parameters:
//   a0    — pledge influence (protocol param, rational)
//   n_opt — desired number of pools (protocol param)
//   r     — reward pot available for this epoch
//   sigma — pool stake / total stake (rational, pool WITH hypothetical delegator)
//   p     — pledge / total stake (rational, capped at z0)
// ---------------------------------------------------------------------------
fn max_pool_prime(a0_num: u64, a0_den: u64, n_opt: u64, r: u64, sigma: &Rat, p_raw: &Rat) -> u64 {
    let n_opt = n_opt.max(1);
    let a0 = Rat::from_u64(a0_num, a0_den.max(1));
    let z0 = Rat::from_u64(1, n_opt);
    let sigma_c = sigma.min_rat(&z0);
    let p = p_raw.min_rat(&z0);

    // factor4 = (z0 - sigma') / z0
    let f4 = z0.sub(&sigma_c).div(&z0);
    // factor3 = (sigma' - p' * factor4) / z0
    let f3 = sigma_c.sub(&p.mul(&f4)).div(&z0);
    // factor2 = sigma' + p' * a0 * factor3
    let f2 = sigma_c.add(&p.mul(&a0).mul(&f3));
    // factor1 = R / (1 + a0)
    let one = Rat::from_u64(1, 1);
    let f1 = Rat::new(BigInt::from(r), BigInt::from(1)).div(&one.add(&a0));

    f1.mul(&f2).floor_u64()
}

/// `Either Coin (Credential Staking)`: `[0, coin]` or `[1, [0|1, bstr(28)]]`.
fn read_non_myopic_key(
    decoder: &mut minicbor::Decoder<'_>,
    index: usize,
) -> Result<NonMyopicKey, FilterArgError> {
    match decoder.array() {
        Ok(Some(2)) => {}
        other => {
            return Err(err(format!(
                "element {index}: expected Either array(2), got {other:?}"
            )))
        }
    }
    match decoder.u8() {
        Ok(0) => decoder
            .u64()
            .map(NonMyopicKey::Coin)
            .map_err(|e| err(format!("element {index}: Left coin: {e}"))),
        Ok(1) => super::filter::read_credential(decoder, index)
            .map(|(kind, hash)| NonMyopicKey::Credential(kind, hash)),
        Ok(tag) => Err(err(format!(
            "element {index}: Either tag {tag}, expected 0 or 1"
        ))),
        Err(e) => Err(err(format!("element {index}: Either tag: {e}"))),
    }
}

/// Handle GetNonMyopicMemberRewards (tag 2).
///
/// This is dugite's OWN approximation of cardano-ledger's `getNonMyopicMemberRewards`
/// (`Shelley/API/Wallet.hs`), NOT its formula: it assumes ideal performance (no
/// `percentile'` of the pool's likelihood history), takes the reward pot from the reserves
/// rather than `rewardPotNM`, ranks no `getTopRankedPools` and applies no
/// `spssPledge <= spssSelfDelegatedOwnersStake` gate. Only the wire shape (request and reply
/// keys) is Haskell's; the values stay open.
///
/// For each requested stake amount `t` and each registered pool:
///
/// 1. Compute the epoch reward pot:
///    `R = floor(rho * reserves) * (1 - tau)`
///    (Uses eta = 1, the non-myopic / ideal-performance assumption.)
/// 2. Compute total stake (circulation):
///    `total_stake = max_lovelace_supply - reserves`
/// 3. For each pool (active stake `s`, pledge `pledge`):
///    `sigma_hyp = (s + t) / total_stake` — pool stake with hypothetical delegator
///    `p_raw     = pledge / total_stake`
///    `max_pool  = maxPool'(a0, nOpt, R, sigma_hyp, p_raw)`
/// 4. Hypothetical delegator share (assuming ideal performance, perf = 1):
///    If `max_pool > cost`:
///    `member_reward = floor((max_pool - cost) * (1 - margin) * t / (s + t))`
///    Otherwise: `member_reward = 0`
///
/// The result is a map from pool_id to expected lovelace reward for each
/// requested stake amount, suitable for the cardano-wallet delegation advisor.
///
/// The cost is requested keys times pools, in cardano-node too. `abandoned` is asked before
/// each key: once it says that nobody waits for the answer, the rest is not computed.
pub fn handle_non_myopic_rewards_unless(
    state: &NodeStateSnapshot,
    decoder: &mut minicbor::Decoder<'_>,
    abandoned: &dyn Fn() -> bool,
) -> QueryResult {
    debug!("Query: GetNonMyopicMemberRewards");

    // --- decode the request: `Set (Either Coin (Credential Staking))` ---
    //
    // `GetNonMyopicMemberRewards creds -> toCBOR creds` (ouroboros-consensus
    // release-5.4.0.1 `Shelley/Ledger/Query.hs` L730-731, L841): cardano-binary's
    // `ToCBOR (Set a)` (tag 258, definite array) of `ToCBOR (Either a b)`
    // (`array(2) [0, coin]` / `array(2) [1, credential]`, cardano-binary
    // `ToCBOR.hs` L688-690). The result is a `Map` keyed by the same type, so a
    // client reads each answer back under the key it asked with. A request that
    // is not that shape is a decoding failure; the empty set is an empty answer
    // (`Map.fromSet` of nothing), not a default amount.
    let keys = match super::filter::filter_arg_binary(
        decoder,
        "GetNonMyopicMemberRewards",
        super::filter::SetArgShape::Required,
        OnEmptySet::NoItems,
        read_non_myopic_key,
        cmp_non_myopic_key,
    ) {
        Ok(keys) => keys.unwrap_or_default(),
        Err(e) => return *e,
    };
    // The requested stake `t` per key: a `Left` amount as given, a `Right`
    // credential its stake in the current snapshot (0 when it is not delegated to a
    // registered pool). One pass over the accounts serves every requested credential.
    let wanted: std::collections::HashSet<(u8, &[u8])> = keys
        .iter()
        .filter_map(|k| match k {
            NonMyopicKey::Credential(kind, hash) => Some((*kind, hash.as_slice())),
            NonMyopicKey::Coin(_) => None,
        })
        .collect();
    let mut credential_stake: std::collections::HashMap<(u8, &[u8]), u64> =
        std::collections::HashMap::new();
    if !wanted.is_empty() {
        for account in &state.stake_addresses {
            let key = (account.credential_type, account.credential_hash.as_slice());
            if wanted.contains(&key) {
                credential_stake.insert(key, account.active_stake);
            }
        }
    }
    let stake_amounts: Vec<(NonMyopicKey, u64)> = keys
        .iter()
        .map(|key| {
            let t = match key {
                NonMyopicKey::Coin(c) => *c,
                NonMyopicKey::Credential(kind, hash) => credential_stake
                    .get(&(*kind, hash.as_slice()))
                    .copied()
                    .unwrap_or(0),
            };
            (key.clone(), t)
        })
        .collect();

    // --- reward pot (eta = 1: non-myopic ideal-performance assumption) ---
    //
    // R_gross = floor(rho * reserves)
    // R_net   = R_gross - floor(tau * R_gross)
    //         = R_gross * (1 - tau)
    let rho_num = state.protocol_params.rho_num;
    let rho_den = state.protocol_params.rho_den.max(1);
    let tau_num = state.protocol_params.tau_num;
    let tau_den = state.protocol_params.tau_den.max(1);

    let r_gross = Rat::from_u64(rho_num, rho_den)
        .mul(&Rat::new(BigInt::from(state.reserves), BigInt::from(1)))
        .floor_u64();
    let treasury_cut = Rat::from_u64(tau_num, tau_den)
        .mul(&Rat::new(BigInt::from(r_gross), BigInt::from(1)))
        .floor_u64();
    let reward_pot = r_gross.saturating_sub(treasury_cut);

    // --- total stake (circulation = max_supply - reserves) ---
    //
    // This is sigma's denominator in maxPool', matching calculate_rewards().
    let total_stake = state.max_lovelace_supply.saturating_sub(state.reserves);
    if total_stake == 0 || reward_pot == 0 {
        // No rewards computable — return empty maps for each requested amount.
        let result = stake_amounts
            .into_iter()
            .map(|(key, _)| NonMyopicRewardEntry {
                key,
                pool_rewards: Vec::new(),
            })
            .collect();
        return QueryResult::NonMyopicMemberRewards(result);
    }

    // --- protocol params needed for maxPool' ---
    let a0_num = state.protocol_params.a0_num;
    let a0_den = state.protocol_params.a0_den.max(1);
    let n_opt = state.protocol_params.n_opt.max(1);

    // --- pool-params lookup: pool_id -> (pledge, cost, margin_num, margin_den) ---
    let pool_params_map: std::collections::HashMap<
        &[u8],
        &crate::node::n2c_query::types::PoolParamsSnapshot,
    > = state
        .pool_params_entries
        .iter()
        .map(|pp| (pp.pool_id.as_slice(), pp))
        .collect();

    // --- compute per-amount results ---
    let mut result = Vec::new();

    for (key, myopic_stake) in stake_amounts {
        if abandoned() {
            return QueryResult::refused("GetNonMyopicMemberRewards: stopped, the client has left");
        }
        let mut pool_rewards: Vec<(Vec<u8>, u64)> = Vec::new();

        for pool in &state.stake_pools {
            let pool_active_stake = pool.stake;

            // Retrieve registered params; use conservative defaults if missing.
            let (pledge, cost, margin_num, margin_den) =
                if let Some(pp) = pool_params_map.get(pool.pool_id.as_slice()) {
                    (pp.pledge, pp.cost, pp.margin_num, pp.margin_den.max(1))
                } else {
                    // Pool has stake distribution entry but no registered params
                    // (unusual, but handle gracefully with zero reward).
                    continue;
                };

            // Hypothetical pool stake: current active stake + the candidate amount.
            // This is the core of the non-myopic model — the delegator is added
            // to this pool, increasing sigma by t/total_stake.
            let hyp_pool_stake = pool_active_stake.saturating_add(myopic_stake);

            // sigma_hyp = (pool_active_stake + t) / total_stake
            let sigma_hyp = Rat::from_u64(hyp_pool_stake, total_stake);

            // p_raw = pledge / total_stake
            let p_raw = Rat::from_u64(pledge, total_stake);

            // maxPool'(sigma_hyp, p_raw) — assumes ideal performance (perf = 1)
            let max_pool = max_pool_prime(a0_num, a0_den, n_opt, reward_pot, &sigma_hyp, &p_raw);

            // Hypothetical member reward for `myopic_stake`:
            //   if max_pool > cost:
            //     member_reward = floor((max_pool - cost) * (1 - margin) * t / (s + t))
            let member_reward = if max_pool > cost && hyp_pool_stake > 0 {
                let remainder = max_pool - cost;
                let one_minus_margin =
                    Rat::from_u64(margin_den - margin_num.min(margin_den), margin_den);
                let delegator_fraction = Rat::from_u64(myopic_stake, hyp_pool_stake);
                Rat::new(BigInt::from(remainder), BigInt::from(1))
                    .mul(&one_minus_margin)
                    .mul(&delegator_fraction)
                    .floor_u64()
            } else {
                0
            };

            pool_rewards.push((pool.pool_id.clone(), member_reward));
        }

        result.push(NonMyopicRewardEntry { key, pool_rewards });
    }

    QueryResult::NonMyopicMemberRewards(result)
}

/// Handle GetCurrentPParams (tag 3): the ledger's `PParams era`, in the ledger's era.
///
/// `GetCurrentPParams -> toCBOR` (ouroboros-consensus release-5.4.0.1
/// `Shelley/Ledger/Query.hs` L902), and `ToCBOR (PParams era)` is `toEraCBOR @era`
/// (cardano-ledger rev 95b369053fd3 `Core/PParams.hs` L221-222): a Shelley ledger answers
/// with Shelley's `PParams`, not Conway's.
pub(crate) fn handle_current_pparams(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetCurrentPParams");
    match ShelleyBasedEra::from_hfc_index(state.era) {
        Some(era) => QueryResult::ProtocolParams(Box::new(state.protocol_params.clone()), era),
        None => QueryResult::refused(format!(
            "GetCurrentPParams: no Shelley-based era {}",
            state.era
        )),
    }
}

/// Handle GetGenesisConfig (tag 11) -- CompactGenesis.
pub(crate) fn handle_genesis_config(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetGenesisConfig");
    if let Some(ref gc) = state.genesis_config {
        QueryResult::GenesisConfig(Box::new(gc.clone()))
    } else {
        // Fallback: genesis config from node state fields
        QueryResult::GenesisConfig(Box::new(GenesisConfigSnapshot {
            system_start: state.system_start.clone(),
            network_magic: state.network_magic,
            network_id: if state.network_magic == 764824073 {
                1
            } else {
                0
            },
            active_slots_coeff_num: state.active_slots_coeff_num,
            active_slots_coeff_den: state.active_slots_coeff_den,
            security_param: state.security_param,
            epoch_length: state.epoch_length,
            slots_per_kes_period: state.slots_per_kes_period,
            max_kes_evolutions: state.max_kes_evolutions,
            slot_length_micros: state.slot_length_micros,
            update_quorum: state.update_quorum,
            max_lovelace_supply: state.max_lovelace_supply,
            protocol_params: ShelleyPParamsSnapshot {
                min_fee_a: state.protocol_params.min_fee_a,
                min_fee_b: state.protocol_params.min_fee_b,
                max_block_body_size: state.protocol_params.max_block_body_size as u32,
                max_tx_size: state.protocol_params.max_tx_size as u32,
                max_block_header_size: state.protocol_params.max_block_header_size as u16,
                key_deposit: state.protocol_params.key_deposit,
                pool_deposit: state.protocol_params.pool_deposit,
                e_max: state.protocol_params.e_max as u32,
                n_opt: state.protocol_params.n_opt as u16,
                a0_num: state.protocol_params.a0_num,
                a0_den: state.protocol_params.a0_den,
                rho_num: state.protocol_params.rho_num,
                rho_den: state.protocol_params.rho_den,
                tau_num: state.protocol_params.tau_num,
                tau_den: state.protocol_params.tau_den,
                d_num: 0,
                d_den: 1,
                extra_entropy: None,
                protocol_version_major: state.protocol_params.protocol_version_major,
                protocol_version_minor: state.protocol_params.protocol_version_minor,
                min_utxo_value: 0,
                min_pool_cost: state.protocol_params.min_pool_cost,
            },
            gen_delegs: Vec::new(),
        }))
    }
}

/// Handle GetAccountState (tag 29) -- treasury + reserves.
pub(crate) fn handle_account_state(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetAccountState");
    QueryResult::AccountState {
        treasury: state.treasury,
        reserves: state.reserves,
    }
}

/// The first protocol version at which the snapshot fields dugite writes as constants
/// can be non-trivial: Dijkstra (`eraProtVerLow @DijkstraEra = 12`) introduces
/// `ppLeiosCommitteeSize`, so from there `msLeiosCommitteeSize`, `ssLeiosCommittee`
/// and `spssBlsKey` (`State/SnapShots.hs` L386-447, L197, cardano-ledger
/// 95b369053fd3) need not be 0 / empty / `SNothing`.
const SNAPSHOT_CONSTANTS_UNSUPPORTED_FROM_PV: u64 = 12;

/// Guard for the two queries whose reply carries `SnapShots`.
///
/// `encode_snapshots` writes `msLeiosCommitteeSize = 0`, an empty `ssLeiosCommittee`
/// and `spssBlsKey = SNothing` without reading them from the ledger, because dugite's
/// ledger carries none of the three (an imported state that holds any of them is
/// refused). That is exactly what a cardano-node 11.2.x writes before Dijkstra. At
/// protocol version 12 or later the constants may be wrong, so the query is refused
/// with an error instead of answered with bytes that might not be the node's.
/// Lifting the refusal is tracked in #1442.
fn snapshot_constants_unsupported(state: &NodeStateSnapshot, query: &str) -> Option<QueryResult> {
    let pv = state.protocol_params.protocol_version_major;
    if pv >= SNAPSHOT_CONSTANTS_UNSUPPORTED_FROM_PV {
        warn!(
            protocol_version_major = pv,
            "Query: {query} refused: the Leios committee and pool BLS keys are not tracked \
             at this protocol version"
        );
        return Some(QueryResult::refused(format!(
            "{query} is not supported at protocol version {pv}: the snapshots' Leios \
             committee and pool BLS keys (Dijkstra) are not tracked"
        )));
    }
    None
}

/// Handle DebugEpochState (tag 8).
///
/// Returns the full Haskell-compatible `EpochState` structure:
/// `array(4) [ChainAccountState, LedgerState, SnapShots, NonMyopic]`
///
/// `ChainAccountState` = `array(2)[treasury, reserves]`
/// `LedgerState`       = `array(2)[CertState, UTxOState]`, real `GovState`
///                       + pool-retirement + DRep + committee data embedded
///                       (#1027); every other sub-field this codebase does
///                       not independently track is structurally-correct
///                       but empty (see [`QueryResult::DebugEpochState`]).
/// `SnapShots`         = `array(4)[Mark array(3), Set array(2), Go array(1), fee]` with real data (11.2.x wrappers)
/// `NonMyopic`         = `array(2)[likelihoods_map, reward_pot]` with real data (#1067)
///
/// Tools like db-analyser expect the EpochState structure at the top level of
/// the result; the SnapShots field at position [2] is typically what callers
/// need for epoch-boundary analysis.
pub(crate) fn handle_debug_epoch_state(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: DebugEpochState");
    if let Some(refused) = snapshot_constants_unsupported(state, "DebugEpochState") {
        return refused;
    }
    QueryResult::DebugEpochState {
        epoch: state.epoch.0,
        treasury: state.treasury,
        reserves: state.reserves,
        snap_mark: Box::new(state.snap_mark.clone()),
        snap_set: Box::new(state.snap_set.clone()),
        snap_go: Box::new(state.snap_go.clone()),
        snap_fee: state.snap_fee,
        gov: Box::new(super::governance::gov_state_snapshot(state)),
        retiring: state.pending_retirements.clone(),
        dreps: state.drep_entries.clone(),
        committee: Box::new(state.committee.clone()),
        gen_delegs: state.gen_delegs.clone(),
        non_myopic: Box::new(state.non_myopic.clone()),
        ledger_detail: state.ledger_detail.clone(),
    }
}

/// Handle DebugNewEpochState (tag 12) — full Haskell-compatible NewEpochState.
///
/// cncli's `snapshot` command uses this query to extract the per-credential
/// stake distribution (mark/set/go snapshots) for pool leader-schedule
/// computation.  We return the full array(7) structure that Haskell encodes.
pub(crate) fn handle_debug_new_epoch_state(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: DebugNewEpochState");
    if let Some(refused) = snapshot_constants_unsupported(state, "DebugNewEpochState") {
        return refused;
    }

    // NewEpochState [1] = nesBprev (`blocksBefore`), [2] = nesBcur (`blocksCurrent`).
    // These were the wrong way round: the CURRENT epoch's counts were reported as the
    // previous epoch's and `blocksCurrent` was always empty.
    let blocks_made_prev: Vec<(Vec<u8>, u64)> = state.prev_epoch_blocks_by_pool.clone();
    let blocks_made_cur: Vec<(Vec<u8>, u64)> = state.epoch_blocks_by_pool.clone();

    QueryResult::DebugNewEpochState {
        epoch: state.epoch.0,
        blocks_made_prev,
        blocks_made_cur,
        treasury: state.treasury,
        reserves: state.reserves,
        snap_mark: Box::new(state.snap_mark.clone()),
        snap_set: Box::new(state.snap_set.clone()),
        snap_go: Box::new(state.snap_go.clone()),
        snap_fee: state.snap_fee,
        // nesPd is the FROZEN distribution, not the live pool set.
        //
        // This passed `stake_pools` — `certs.pool_params` joined with live stake — so
        // `stakeDistrib` reported whichever pools are registered RIGHT NOW. A real
        // cardano-node reports the `set` snapshot: measured on the devnet it listed a
        // pool that is no longer registered and omitted one registered since, because
        // the distribution is two boundaries old by construction. Same class as
        // #922/#950 — answering a frozen query from live state — and this one feeds the
        // leader schedule, so it is not cosmetic.
        //
        // `pool_distr` is the distribution #964 already derived from
        // `snapshots.set`, with its own `ssTotalActiveStake` as the denominator.
        total_active_stake: state.pool_distr_total_active_stake,
        pool_distr: state.pool_distr.clone(),
        gov: Box::new(super::governance::gov_state_snapshot(state)),
        retiring: state.pending_retirements.clone(),
        dreps: state.drep_entries.clone(),
        committee: Box::new(state.committee.clone()),
        gen_delegs: state.gen_delegs.clone(),
        non_myopic: Box::new(state.non_myopic.clone()),
        possible_reward_update: state.possible_reward_update.get(&state.snap_go),
        ledger_detail: state.ledger_detail.clone(),
    }
}

/// Handle DebugChainDepState (tag 13).
///
/// Returns the Haskell-compatible `PraosState` CBOR structure.  Haskell uses
/// `encodeVersion 0` (from `Ouroboros.Consensus.Util.Versioned`) which wraps
/// the payload as `array(2)[0, payload]`.  The payload is `array(8)` containing
/// the eight `PraosState` fields from `ouroboros-consensus-protocol-3.0.1.0`
/// (the version shipped with cardano-node 11.0.1).
///
/// Field order: lastSlot, ocertCounters, evolvingNonce, candidateNonce,
/// epochNonce, previousEpochNonce, labNonce, lastEpochBlockNonce.
///
/// This used to emit `array(7)`, omitting `praosStatePreviousEpochNonce` on the
/// documented assumption that the field existed only on an unreleased branch.
/// That assumption expired with cardano-node 11.0.x, whose decoder is
/// `enforceSize "PraosState" 8` with no 7-field fallback, so every 11.x client
/// rejected the response outright (#902).
pub(crate) fn handle_debug_chain_dep_state(state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: DebugChainDepState");
    let (last_slot, is_origin) = match state.tip.point.slot() {
        Some(s) => (s.0, false),
        None => (0, true),
    };
    // Sort by issuer key hash so the CBOR map is deterministic across calls
    // (the source is a HashMap; iteration order would otherwise vary and the
    // response would not be byte-stable for the parity suite).
    let mut ocert_counters = state.opcert_counters.clone();
    ocert_counters.sort_by(|a, b| a.0.cmp(&b.0));

    QueryResult::DebugChainDepState {
        last_slot,
        last_slot_is_origin: is_origin,
        ocert_counters,
        evolving_nonce: state.evolving_nonce.clone(),
        candidate_nonce: state.candidate_nonce.clone(),
        epoch_nonce: state.epoch_nonce.clone(),
        previous_epoch_nonce: state.previous_epoch_nonce.clone(),
        lab_nonce: state.lab_nonce.clone(),
        last_epoch_block_nonce: state.last_epoch_block_nonce.clone(),
    }
}

/// Handle GetRewardProvenance (tag 14) — answered with an explicit error.
///
/// dugite used to reply with a self-invented `array(4)`
/// `[epoch, rewards_pot, treasury_tax, active_stake]`. Haskell's result type is
/// `SL.RewardProvenance`, a **16-field `Rec`** (oracle-verified against
/// cardano-ledger `Shelley/RewardProvenance.hs`), encoded via
/// `LC.toEraCBOR @era`:
///
/// ```haskell
/// data RewardProvenance = RewardProvenance
///   { spe :: !Word64, blocks :: !BlocksMade, maxLL :: !Coin
///   , deltaR1 :: !Coin, deltaR2 :: !Coin, r :: !Coin, totalStake :: !Coin
///   , blocksCount :: !Integer, d :: !Rational, expBlocks :: !Integer
///   , eta :: !Rational, rPot :: !Coin, deltaT1 :: !Coin, activeStake :: !Coin
///   , pools :: !(Map (KeyHash StakePool) RewardProvenancePool)
///   , desirabilities :: !(Map (KeyHash StakePool) Desirability)
///   }
/// ```
///
/// So the old reply was **structurally undecodable** by any real client: a
/// decoder expecting 16 fields fails on 4 with `DeserialiseFailure`, the #993 /
/// #968 shape — and it fails with a confusing framing error rather than
/// anything actionable.
///
/// An explicit error is returned instead of the wrong shape, following #993's
/// conclusion that an undecodable reply is worse than an honest refusal. Note
/// the direction: upstream ANSWERS this query, so dugite is deliberately choosing
/// a false reject over a false answer for a query with **no cardano-cli
/// exposure** at all. Filling it in faithfully needs `RewardProvenancePool` and
/// `Desirability` per pool plus the deltaR1/deltaR2/eta/expBlocks terms of the
/// reward calculation, none of which dugite currently retains after a boundary —
/// tracked separately rather than approximated here, because a plausible-looking
/// 16-field answer built from guesses would be worse than either option.
pub(crate) fn handle_reward_provenance(_state: &NodeStateSnapshot) -> QueryResult {
    debug!("Query: GetRewardProvenance (tag 14) — unsupported, returning an error");
    QueryResult::refused(
        "GetRewardProvenance (tag 14) is not supported by dugite. Its Haskell result \
         is a 16-field RewardProvenance record; dugite does not retain the \
         deltaR1/deltaR2/eta/expBlocks terms or the per-pool desirabilities needed \
         to answer it faithfully, and a wrong-arity reply would be undecodable. \
         Use GetRewardInfoPools (tag 18) for per-pool reward data.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::n2c_query::types::{
        NodeStateSnapshot, ProtocolParamsSnapshot, StakePoolSnapshot,
    };

    fn make_state() -> NodeStateSnapshot {
        NodeStateSnapshot {
            epoch: dugite_primitives::time::EpochNo(42),
            treasury: 1_000_000_000,
            reserves: 10_000_000_000,
            pool_count: 3,
            utxo_count: 5000,
            block_number: dugite_primitives::time::BlockNo(999),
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
                    stake: 500_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                },
                StakePoolSnapshot {
                    pool_id: vec![2u8; 28],
                    stake: 500_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                },
            ],
            ..NodeStateSnapshot::default()
        }
    }

    #[test]
    fn test_debug_epoch_state() {
        let state = make_state();
        let result = handle_debug_epoch_state(&state);
        match result {
            QueryResult::DebugEpochState {
                treasury, reserves, ..
            } => {
                assert_eq!(treasury, 1_000_000_000);
                assert_eq!(reserves, 10_000_000_000);
            }
            _ => panic!("Expected DebugEpochState"),
        }
    }

    #[test]
    fn test_debug_new_epoch_state() {
        let state = make_state();
        let result = handle_debug_new_epoch_state(&state);
        match result {
            QueryResult::DebugNewEpochState {
                epoch,
                treasury,
                reserves,
                ..
            } => {
                assert_eq!(epoch, 42);
                assert_eq!(treasury, 1_000_000_000);
                assert_eq!(reserves, 10_000_000_000);
            }
            _ => panic!("Expected DebugNewEpochState"),
        }
    }

    /// At protocol version 12 (Dijkstra) the snapshot fields dugite writes as
    /// constants (Leios committee size, Leios committee, pool BLS key) may be
    /// non-trivial, so both snapshot-carrying queries are refused rather than
    /// answered with bytes that may not be the node's. PV 11 still answers.
    #[test]
    fn snapshot_queries_are_refused_from_protocol_version_12() {
        let mut state = make_state();
        state.protocol_params.protocol_version_major = 11;
        assert!(matches!(
            handle_debug_epoch_state(&state),
            QueryResult::DebugEpochState { .. }
        ));
        assert!(matches!(
            handle_debug_new_epoch_state(&state),
            QueryResult::DebugNewEpochState { .. }
        ));
        state.protocol_params.protocol_version_major = 12;
        for r in [
            handle_debug_epoch_state(&state),
            handle_debug_new_epoch_state(&state),
        ] {
            match r {
                QueryResult::Error(msg) => {
                    assert!(msg.contains("protocol version 12"), "{msg}")
                }
                other => panic!("expected a refusal at PV12, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_debug_chain_dep_state() {
        let state = make_state();
        let result = handle_debug_chain_dep_state(&state);
        match result {
            QueryResult::DebugChainDepState { last_slot, .. } => {
                assert_eq!(last_slot, 0); // origin tip
            }
            _ => panic!("Expected DebugChainDepState"),
        }
    }

    /// #1030 item 5: tag 14 must answer with an EXPLICIT ERROR, not a
    /// well-formed-but-wrong `array(4)`.
    ///
    /// The two tests this replaces asserted the invented shape's arithmetic
    /// (`pot = reserves * rho`, `tax = pot * tau`) and so PINNED the divergence:
    /// they were green for a reply no client could decode, because Haskell's
    /// `SL.RewardProvenance` is a 16-field `Rec`. The same shape as #968, where
    /// the test helper encoded the same wrong frame as the code.
    #[test]
    fn test_reward_provenance_is_an_explicit_error_not_a_wrong_shape() {
        let state = make_state();
        match handle_reward_provenance(&state) {
            QueryResult::Error(msg) => {
                assert!(
                    msg.contains("GetRewardProvenance"),
                    "the error must name the query so a client can act on it: {msg}"
                );
                assert!(
                    msg.contains("GetRewardInfoPools") || msg.contains("tag 18"),
                    "point the caller at the supported alternative: {msg}"
                );
            }
            other => panic!(
                "tag 14 must return an explicit error rather than a fabricated \
                 payload — a wrong-arity reply is undecodable (#993). Got {other:?}"
            ),
        }
    }

    /// The reserves value must not change the answer: there is no arithmetic left
    /// to get wrong, which is the point of removing the variant.
    #[test]
    fn test_reward_provenance_error_is_state_independent() {
        let mut state = make_state();
        state.reserves = 0;
        assert!(matches!(
            handle_reward_provenance(&state),
            QueryResult::Error(_)
        ));
    }

    #[test]
    fn test_current_pparams() {
        let state = make_state();
        let result = handle_current_pparams(&state);
        match result {
            QueryResult::ProtocolParams(pp, _) => {
                assert_eq!(pp.rho_num, 3);
                assert_eq!(pp.rho_den, 1000);
            }
            _ => panic!("Expected ProtocolParams"),
        }
    }

    #[test]
    fn test_account_state() {
        let state = make_state();
        let result = handle_account_state(&state);
        match result {
            QueryResult::AccountState { treasury, reserves } => {
                assert_eq!(treasury, 1_000_000_000);
                assert_eq!(reserves, 10_000_000_000);
            }
            _ => panic!("Expected AccountState"),
        }
    }

    #[test]
    fn test_genesis_config_from_snapshot() {
        use crate::node::n2c_query::types::GenesisConfigSnapshot;
        let state = NodeStateSnapshot {
            genesis_config: Some(GenesisConfigSnapshot {
                system_start: "2022-04-01T00:00:00Z".to_string(),
                network_magic: 2,
                network_id: 0,
                active_slots_coeff_num: 1,
                active_slots_coeff_den: 20,
                security_param: 2160,
                epoch_length: 86400,
                slots_per_kes_period: 129600,
                max_kes_evolutions: 62,
                slot_length_micros: 1_000_000,
                update_quorum: 5,
                max_lovelace_supply: 45_000_000_000_000_000,
                protocol_params: crate::node::n2c_query::types::ShelleyPParamsSnapshot {
                    min_fee_a: 44,
                    min_fee_b: 155381,
                    max_block_body_size: 90112,
                    max_tx_size: 16384,
                    max_block_header_size: 1100,
                    key_deposit: 2_000_000,
                    pool_deposit: 500_000_000,
                    e_max: 18,
                    n_opt: 500,
                    a0_num: 3,
                    a0_den: 10,
                    rho_num: 3,
                    rho_den: 1000,
                    tau_num: 2,
                    tau_den: 10,
                    d_num: 0,
                    d_den: 1,
                    extra_entropy: None,
                    protocol_version_major: 9,
                    protocol_version_minor: 0,
                    min_utxo_value: 0,
                    min_pool_cost: 170_000_000,
                },
                gen_delegs: Vec::new(),
            }),
            ..NodeStateSnapshot::default()
        };
        let result = handle_genesis_config(&state);
        match result {
            QueryResult::GenesisConfig(gc) => {
                assert_eq!(gc.network_magic, 2);
                assert_eq!(gc.network_id, 0);
                assert_eq!(gc.epoch_length, 86400);
            }
            _ => panic!("Expected GenesisConfig"),
        }
    }

    #[test]
    fn test_genesis_config_fallback() {
        // No genesis_config set — should use fallback from state fields
        let state = NodeStateSnapshot {
            system_start: "2022-04-01T00:00:00Z".to_string(),
            network_magic: 2,
            epoch_length: 86400,
            security_param: 2160,
            ..NodeStateSnapshot::default()
        };
        let result = handle_genesis_config(&state);
        match result {
            QueryResult::GenesisConfig(gc) => {
                assert_eq!(gc.network_magic, 2);
                assert_eq!(gc.network_id, 0); // non-mainnet magic → testnet
                assert_eq!(gc.epoch_length, 86400);
            }
            _ => panic!("Expected GenesisConfig"),
        }
    }

    #[test]
    fn test_genesis_config_mainnet_network_id() {
        let state = NodeStateSnapshot {
            network_magic: 764824073, // mainnet
            ..NodeStateSnapshot::default()
        };
        let result = handle_genesis_config(&state);
        match result {
            QueryResult::GenesisConfig(gc) => {
                assert_eq!(gc.network_id, 1); // mainnet = 1
            }
            _ => panic!("Expected GenesisConfig"),
        }
    }

    /// Build a NodeStateSnapshot suitable for non-myopic reward tests.
    ///
    /// Uses a toy network with:
    ///   max_lovelace_supply = 1_000_000_000_000  (1 T)
    ///   reserves            =   900_000_000_000  (900 B) => circulation = 100 B
    ///   rho = 3/1000,  tau = 2/10
    ///   a0  = 3/10,    nOpt = 10
    ///
    /// R_gross = floor(3/1000 * 900B) = 2_700_000_000
    /// treasury = floor(2/10 * 2_700_000_000) = 540_000_000
    /// reward_pot = 2_700_000_000 - 540_000_000 = 2_160_000_000
    /// `toCBOR (Set (Either Coin ..))` of `Left` amounts.
    fn coin_request(amounts: &[u64]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(amounts.len() as u64).ok();
        for amount in amounts {
            enc.array(2).ok();
            enc.u8(0).ok();
            enc.u64(*amount).ok();
        }
        buf
    }

    fn make_nm_state() -> NodeStateSnapshot {
        use crate::node::n2c_query::types::PoolParamsSnapshot;
        NodeStateSnapshot {
            max_lovelace_supply: 1_000_000_000_000,
            reserves: 900_000_000_000,
            stake_pools: vec![
                // Pool A: 50B stake, pledge 10B, cost 340M, margin 5%
                StakePoolSnapshot {
                    pool_id: vec![0xAAu8; 28],
                    stake: 50_000_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                },
                // Pool B: 30B stake, pledge 1B, cost 340M, margin 1%
                StakePoolSnapshot {
                    pool_id: vec![0xBBu8; 28],
                    stake: 30_000_000_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                },
            ],
            pool_params_entries: vec![
                PoolParamsSnapshot {
                    pool_id: vec![0xAAu8; 28],
                    vrf_keyhash: vec![0u8; 32],
                    pledge: 10_000_000_000,
                    cost: 340_000_000,
                    margin_num: 5,
                    margin_den: 100,
                    reward_account: vec![0u8; 29],
                    owners: vec![],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                },
                PoolParamsSnapshot {
                    pool_id: vec![0xBBu8; 28],
                    vrf_keyhash: vec![0u8; 32],
                    pledge: 1_000_000_000,
                    cost: 340_000_000,
                    margin_num: 1,
                    margin_den: 100,
                    reward_account: vec![1u8; 29],
                    owners: vec![],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                },
            ],
            protocol_params: ProtocolParamsSnapshot {
                rho_num: 3,
                rho_den: 1000,
                tau_num: 2,
                tau_den: 10,
                a0_num: 3,
                a0_den: 10,
                n_opt: 10,
                ..ProtocolParamsSnapshot::default()
            },
            ..NodeStateSnapshot::default()
        }
    }

    #[test]
    fn test_non_myopic_rewards_basic() {
        let state = make_nm_state();

        // Request 1B lovelace hypothetical stake
        let myopic = 1_000_000_000u64;
        let buf = coin_request(&[myopic]);
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_non_myopic_rewards(&state, &mut dec);
        let entries = match result {
            QueryResult::NonMyopicMemberRewards(e) => e,
            _ => panic!("Expected NonMyopicMemberRewards"),
        };

        assert_eq!(entries.len(), 1, "one entry per requested amount");
        assert_eq!(entries[0].key, NonMyopicKey::Coin(myopic));

        // Both pools have registered params — both should appear.
        assert_eq!(
            entries[0].pool_rewards.len(),
            2,
            "rewards for both registered pools"
        );

        // Verify the formula manually for Pool A.
        //   total_stake      = 1T - 900B = 100B
        //   reward_pot       = floor(3/1000 * 900B) * (1 - 2/10) = 2_700_000_000 * 0.8 = 2_160_000_000
        //   nOpt = 10  => z0 = 1/10
        //   hyp_pool_stake   = 50B + 1B = 51B
        //   sigma_hyp        = 51B/100B = 0.51  > z0(0.1) => capped at 0.1
        //   p_raw            = 10B/100B = 0.10 == z0 => capped at 0.1
        //
        // maxPool'(sigma=0.1, p=0.1):
        //   f4 = (z0 - sigma') / z0  = (0.1-0.1)/0.1 = 0
        //   f3 = (sigma' - p'*f4)/z0 = (0.1 - 0)/0.1 = 1
        //   f2 = sigma' + p'*a0*f3   = 0.1 + 0.1*(3/10)*1 = 0.1 + 0.03 = 0.13
        //   f1 = R/(1+a0)            = 2_160_000_000 / 1.3 = 1_661_538_461.5... => floor = 1_661_538_461
        //   max_pool = floor(f1*f2)  = floor(1_661_538_461 * 0.13) = floor(216_000_000) = 216_000_000
        //
        // delegator_fraction = 1B / 51B
        // member_reward = floor((216M - 340M) * ...) but 216M < cost(340M) => 0
        //
        // Pool A cost (340M) > max_pool (216M) => member_reward = 0.
        let pool_a_entry = entries[0]
            .pool_rewards
            .iter()
            .find(|(id, _)| id == &vec![0xAAu8; 28])
            .expect("Pool A entry missing");
        assert_eq!(
            pool_a_entry.1, 0,
            "Pool A max_pool < cost, member reward must be 0"
        );

        // Pool B is smaller and should yield positive reward.
        //   hyp_pool_stake = 30B + 1B = 31B
        //   sigma_hyp = 31B/100B = 0.31 > z0(0.1) => capped at 0.1
        //   p_raw = 1B/100B = 0.01 < z0 => p = 0.01
        //
        // maxPool'(sigma=0.1, p=0.01):
        //   f4 = (0.1-0.1)/0.1 = 0
        //   f3 = (0.1 - 0.01*0)/0.1 = 1
        //   f2 = 0.1 + 0.01*(3/10)*1 = 0.1 + 0.003 = 0.103
        //   f1 = 2_160_000_000 / 1.3 = 1_661_538_461
        //   max_pool = floor(1_661_538_461 * 0.103) = floor(171_138_461) = 171_138_461
        //
        // 171M < cost(340M) => member_reward = 0 for Pool B too.
        // Both pools are over-saturated: their individual stakes alone already
        // hit z0 = 10%, so adding the hypothetical delegator doesn't change
        // sigma and the small reward_pot yields max_pool < cost.
        // This is expected behaviour: the delegator would earn nothing in either pool.
        let pool_b_entry = entries[0]
            .pool_rewards
            .iter()
            .find(|(id, _)| id == &vec![0xBBu8; 28])
            .expect("Pool B entry missing");
        assert_eq!(
            pool_b_entry.1, 0,
            "Pool B max_pool < cost, member reward must be 0"
        );
    }

    #[test]
    fn test_non_myopic_rewards_large_pot_yields_positive_reward() {
        // Set reward_pot large enough that max_pool > cost.
        //   reserves = 10  (tiny, so circulation = max_supply - 10 ≈ max_supply)
        //   max_lovelace_supply = 45T
        //   rho = 1/1 (100% expansion) => R_gross = reserves = 10
        // That won't work — let's use a simple configuration where
        // the arithmetic produces a positive member reward.
        //
        //   max_lovelace_supply = 1_000_000 (toy)
        //   reserves            =   500_000
        //   rho = 1/1  => R_gross = 500_000
        //   tau = 0/1  => treasury = 0, reward_pot = 500_000
        //   nOpt = 1   => z0 = 1  (no saturation cap)
        //   a0   = 0   => no pledge influence
        //
        //   Pool: stake = 200_000, pledge = 0, cost = 1_000, margin = 0%
        //   total_stake = 1M - 500K = 500_000
        //   myopic = 10_000
        //   sigma_hyp = (200_000 + 10_000) / 500_000 = 0.42 < z0(1) => sigma = 0.42
        //   p_raw = 0
        //   f4 = (1 - 0.42)/1 = 0.58
        //   f3 = (0.42 - 0)/1 = 0.42
        //   f2 = 0.42 + 0*0*0.42 = 0.42
        //   f1 = 500_000 / (1+0) = 500_000
        //   max_pool = floor(500_000 * 0.42) = 210_000
        //
        //   member_reward = floor((210_000 - 1_000) * (1-0) * 10_000 / 210_000)
        //                 = floor(209_000 * 10_000 / 210_000)
        //                 = floor(9_952.38...) = 9_952
        use crate::node::n2c_query::types::PoolParamsSnapshot;
        let state = NodeStateSnapshot {
            max_lovelace_supply: 1_000_000,
            reserves: 500_000,
            stake_pools: vec![StakePoolSnapshot {
                pool_id: vec![0xCCu8; 28],
                stake: 200_000,
                vrf_keyhash: vec![0u8; 32],
                total_circulation: 54_000_000_000_000_000,
                delegator_count: 1,
            }],
            pool_params_entries: vec![PoolParamsSnapshot {
                pool_id: vec![0xCCu8; 28],
                vrf_keyhash: vec![0u8; 32],
                pledge: 0,
                cost: 1_000,
                margin_num: 0,
                margin_den: 1,
                reward_account: vec![0u8; 29],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
            }],
            protocol_params: ProtocolParamsSnapshot {
                rho_num: 1,
                rho_den: 1,
                tau_num: 0,
                tau_den: 1,
                a0_num: 0,
                a0_den: 1,
                n_opt: 1,
                ..ProtocolParamsSnapshot::default()
            },
            ..NodeStateSnapshot::default()
        };

        let myopic = 10_000u64;
        let buf = coin_request(&[myopic]);
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_non_myopic_rewards(&state, &mut dec);
        let entries = match result {
            QueryResult::NonMyopicMemberRewards(e) => e,
            _ => panic!("Expected NonMyopicMemberRewards"),
        };

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pool_rewards.len(), 1);
        let (_, reward) = &entries[0].pool_rewards[0];
        assert_eq!(*reward, 9_952, "member reward should be 9_952 lovelace");
    }

    /// The handler for a client that waits for the whole answer.
    fn handle_non_myopic_rewards(
        state: &NodeStateSnapshot,
        decoder: &mut minicbor::Decoder<'_>,
    ) -> QueryResult {
        handle_non_myopic_rewards_unless(state, decoder, &|| false)
    }

    /// Once nobody waits for the answer, no further key is computed.
    #[test]
    fn test_non_myopic_rewards_stops_when_abandoned() {
        let state = make_nm_state();
        let request = coin_request(&[1, 2, 3, 4, 5]);
        let asked = std::cell::Cell::new(0);
        let result = handle_non_myopic_rewards_unless(
            &state,
            &mut minicbor::Decoder::new(&request),
            &|| {
                asked.set(asked.get() + 1);
                asked.get() == 3
            },
        );
        assert!(matches!(result, QueryResult::Error(_)), "{result:?}");
        assert_eq!(asked.get(), 3);
    }

    /// The handler made for one query passes its own flag down to the loop.
    #[test]
    fn test_non_myopic_rewards_sees_the_flag_of_its_handler() {
        use crate::node::n2c_query::QueryHandler;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let state = crate::node::n2c_query::AcquiredState::from(Arc::new(make_nm_state()));
        // BlockQuery [0, QueryIfCurrent [0, [era, [2, keys]]]]
        let query = [
            &[0x82, 0x00, 0x82, 0x00, 0x82, state.era as u8, 0x82, 0x02][..],
            &coin_request(&[1_000_000]),
        ]
        .concat();
        for abandoned in [false, true] {
            let handler = QueryHandler::new(11).abandoned_by(Arc::new(AtomicBool::new(abandoned)));
            let answer = dugite_network::QueryHandler::handle_query(&handler, &state, &query);
            assert_eq!(answer.is_err(), abandoned, "{answer:?}");
        }
    }

    /// `Map.fromSet` over an empty set is an empty map: there is no default amount.
    #[test]
    fn test_non_myopic_rewards_empty_request_is_an_empty_answer() {
        let state = make_nm_state();
        let buf = coin_request(&[]);
        let mut dec = minicbor::Decoder::new(&buf);
        match handle_non_myopic_rewards(&state, &mut dec) {
            QueryResult::NonMyopicMemberRewards(entries) => assert!(entries.is_empty()),
            _ => panic!("Expected NonMyopicMemberRewards"),
        }
    }

    /// The request is `Set (Either Coin (Credential Staking))`: a bare integer element (the
    /// shape this handler used to read) and a malformed `Either` are decoding failures.
    #[test]
    fn test_non_myopic_rewards_refuses_what_is_not_an_either_set() {
        let state = make_nm_state();
        // tag(258) [1_000_000]: a bare integer is not an `Either`.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(1).ok();
        enc.u64(1_000_000).ok();
        let mut dec = minicbor::Decoder::new(&buf);
        assert!(matches!(
            handle_non_myopic_rewards(&state, &mut dec),
            QueryResult::Error(_)
        ));
        // [2, 5]: an `Either` tag that is neither Left (0) nor Right (1).
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(1).ok();
        enc.array(2).ok();
        enc.u8(2).ok();
        enc.u64(5).ok();
        let mut dec = minicbor::Decoder::new(&buf);
        assert!(matches!(
            handle_non_myopic_rewards(&state, &mut dec),
            QueryResult::Error(_)
        ));
    }

    /// `decodeSetSkel` (cardano-base `FromCBOR.hs` L555-575): tag 258 required, a definite list,
    /// strictly ascending elements. An unordered or duplicated set, an indefinite list and a set
    /// with no tag are decoding failures.
    #[test]
    fn test_non_myopic_rewards_set_is_decoded_as_cardano_binary_does() {
        let state = make_nm_state();
        let left = |enc: &mut minicbor::Encoder<&mut Vec<u8>>, c: u64| {
            enc.array(2).ok();
            enc.u8(0).ok();
            enc.u64(c).ok();
        };
        let tagged = |f: &dyn Fn(&mut minicbor::Encoder<&mut Vec<u8>>)| {
            let mut b = Vec::new();
            let mut e = minicbor::Encoder::new(&mut b);
            f(&mut e);
            b
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "descending",
                tagged(&|e| {
                    e.tag(minicbor::data::Tag::new(258)).ok();
                    e.array(2).ok();
                    left(e, 2);
                    left(e, 1);
                }),
            ),
            (
                "duplicate",
                tagged(&|e| {
                    e.tag(minicbor::data::Tag::new(258)).ok();
                    e.array(2).ok();
                    left(e, 1);
                    left(e, 1);
                }),
            ),
            (
                "indefinite",
                tagged(&|e| {
                    e.tag(minicbor::data::Tag::new(258)).ok();
                    e.begin_array().ok();
                    left(e, 1);
                    e.end().ok();
                }),
            ),
            (
                "no tag",
                tagged(&|e| {
                    e.array(1).ok();
                    left(e, 1);
                }),
            ),
        ];
        for (name, buf) in cases {
            let mut dec = minicbor::Decoder::new(&buf);
            assert!(
                matches!(
                    handle_non_myopic_rewards(&state, &mut dec),
                    QueryResult::Error(_)
                ),
                "{name} must be refused"
            );
        }
    }

    /// A `Right credential` is answered under that credential, with the stake the credential
    /// holds in the current snapshot as `t` (`memShare (Right cred)`): the same pool rewards
    /// as a `Left` of that amount, and a credential that is not delegated has stake 0.
    #[test]
    fn test_non_myopic_rewards_right_credential_uses_its_active_stake() {
        let mut state = make_nm_state();
        // No fixed cost, so the small reward pot still pays something.
        for pool in &mut state.pool_params_entries {
            pool.cost = 0;
        }
        state
            .stake_addresses
            .push(crate::node::n2c_query::types::StakeAddressSnapshot {
                credential_hash: [0x77; 28],
                credential_type: 1,
                delegated_pool: Some([0xAA; 28]),
                reward_balance: 0,
                active_stake: 30_000_000_000,
            });
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(3).ok();
        // A `toCBOR` set is ascending in `Either`'s order: Left, then script, then key.
        enc.array(2).ok();
        enc.u8(0).ok();
        enc.u64(30_000_000_000).ok();
        for (kind, hash) in [(1u8, [0x77u8; 28]), (0u8, [0x88u8; 28])] {
            enc.array(2).ok();
            enc.u8(1).ok();
            enc.array(2).ok();
            enc.u8(kind).ok();
            enc.bytes(&hash).ok();
        }
        let mut dec = minicbor::Decoder::new(&buf);
        let entries = match handle_non_myopic_rewards(&state, &mut dec) {
            QueryResult::NonMyopicMemberRewards(e) => e,
            _ => panic!("Expected NonMyopicMemberRewards"),
        };
        // `Either`'s order: the Left first, then the credentials, script before key.
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].key, NonMyopicKey::Coin(30_000_000_000));
        assert_eq!(entries[1].key, NonMyopicKey::Credential(1, vec![0x77; 28]));
        assert_eq!(entries[2].key, NonMyopicKey::Credential(0, vec![0x88; 28]));
        // The delegated credential holds the same 30B as the `Left`.
        assert_eq!(entries[0].pool_rewards, entries[1].pool_rewards);
        assert!(
            entries[0].pool_rewards.iter().any(|(_, r)| *r > 0),
            "a non-trivial answer, so the comparisons below mean something"
        );
        // The undelegated one has stake 0: not the same answer.
        assert_ne!(entries[0].pool_rewards, entries[2].pool_rewards);
    }

    #[test]
    fn test_non_myopic_rewards_pool_without_params_excluded() {
        // A pool that has stake but no pool_params_entries entry should be
        // silently excluded from the result (we cannot compute its reward).
        use crate::node::n2c_query::types::PoolParamsSnapshot;
        let state = NodeStateSnapshot {
            max_lovelace_supply: 1_000_000,
            reserves: 500_000,
            stake_pools: vec![
                StakePoolSnapshot {
                    pool_id: vec![0xAAu8; 28],
                    stake: 100_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                },
                // Pool B has no pool_params entry — should be excluded.
                StakePoolSnapshot {
                    pool_id: vec![0xBBu8; 28],
                    stake: 100_000,
                    vrf_keyhash: vec![0u8; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                },
            ],
            pool_params_entries: vec![PoolParamsSnapshot {
                pool_id: vec![0xAAu8; 28],
                vrf_keyhash: vec![0u8; 32],
                pledge: 0,
                cost: 1_000,
                margin_num: 0,
                margin_den: 1,
                reward_account: vec![0u8; 29],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
            }],
            protocol_params: ProtocolParamsSnapshot {
                rho_num: 1,
                rho_den: 1,
                tau_num: 0,
                tau_den: 1,
                a0_num: 0,
                a0_den: 1,
                n_opt: 1,
                ..ProtocolParamsSnapshot::default()
            },
            ..NodeStateSnapshot::default()
        };

        let buf = coin_request(&[10_000u64]);
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_non_myopic_rewards(&state, &mut dec);
        let entries = match result {
            QueryResult::NonMyopicMemberRewards(e) => e,
            _ => panic!("Expected NonMyopicMemberRewards"),
        };
        assert_eq!(
            entries[0].pool_rewards.len(),
            1,
            "only Pool A (with registered params) should appear"
        );
        assert_eq!(
            entries[0].pool_rewards[0].0,
            vec![0xAAu8; 28],
            "result should be for Pool A"
        );
    }

    #[test]
    fn test_non_myopic_rewards_zero_reserves_returns_empty() {
        let mut state = make_nm_state();
        state.reserves = 0; // No reserves => reward_pot = 0

        let buf = coin_request(&[1_000_000u64]);
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_non_myopic_rewards(&state, &mut dec);
        match result {
            QueryResult::NonMyopicMemberRewards(entries) => {
                assert_eq!(entries.len(), 1);
                assert!(
                    entries[0].pool_rewards.is_empty(),
                    "zero reserves => no rewards"
                );
            }
            _ => panic!("Expected NonMyopicMemberRewards"),
        }
    }

    /// The `GetNonMyopicMemberRewards` request and reply, byte for byte against ouroboros-consensus'
    /// own golden files at release-ouroboros-consensus-5.4.0.1
    /// (`ouroboros-consensus-cardano/golden/cardano/QueryVersion3/CardanoNodeToClientVersion19/`
    /// `Query_Conway_GetNonMyopicMemberRewards` and `Result_Conway_NonMyopicMemberRewards`),
    /// written by the Haskell encoder: keys are `Either Coin (Credential Staking)`, ordered
    /// Left first and script credentials before key credentials, and the reply sits under the
    /// HFC success wrapper `array(1)`.
    #[test]
    fn non_myopic_member_rewards_matches_the_consensus_golden_files() {
        use crate::node::n2c_query::types::{NodeStateSnapshot, NonMyopicKey};
        let query = hex::decode(concat!(
            "820082068202d90102838200186482018201581ce0a714319812c3f773ba04ec5d6b3ffcd5aad850",
            "06805b047b08254182018200581ca646474b8f5431261506b6c273d307c7569a4eb6c96b42dd4a29520a"
        ))
        .unwrap();
        let reply = hex::decode(concat!(
            "81a382001864a1581ca646474b8f5431261506b6c273d307c7569a4eb6c96b42dd4a29520a03",
            "82018201581ce0a714319812c3f773ba04ec5d6b3ffcd5aad85006805b047b082541a0",
            "82018200581ca646474b8f5431261506b6c273d307c7569a4eb6c96b42dd4a29520aa1581cb16b56f5",
            "ec064be6ac3cab6035efae86b366cc3dc4a0d571603d70e509"
        ))
        .unwrap();
        let pool_a =
            hex::decode("a646474b8f5431261506b6c273d307c7569a4eb6c96b42dd4a29520a").unwrap();
        let pool_b =
            hex::decode("b16b56f5ec064be6ac3cab6035efae86b366cc3dc4a0d571603d70e5").unwrap();
        let script =
            hex::decode("e0a714319812c3f773ba04ec5d6b3ffcd5aad85006805b047b082541").unwrap();

        // Request: `[0, [6, [2, set]]]`: QueryIfCurrent, era 6, tag 2 and the golden's set.
        // The handler decodes exactly the keys the golden carries.
        let mut dec = minicbor::Decoder::new(&query);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "QueryIfCurrent");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 6, "Conway");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 2, "GetNonMyopicMemberRewards");
        let state = NodeStateSnapshot::default();
        match handle_non_myopic_rewards(&state, &mut dec) {
            QueryResult::NonMyopicMemberRewards(entries) => {
                let keys: Vec<_> = entries.iter().map(|e| e.key.clone()).collect();
                assert_eq!(
                    keys,
                    vec![
                        NonMyopicKey::Coin(100),
                        NonMyopicKey::Credential(1, script.clone()),
                        NonMyopicKey::Credential(0, pool_a.clone()),
                    ]
                );
            }
            other => panic!("the golden request must decode, got {other:?}"),
        }

        // Reply: the same keys and values written back out are the golden bytes.
        let entries = vec![
            crate::node::n2c_query::types::NonMyopicRewardEntry {
                // Deliberately out of order: the encoder sorts.
                key: NonMyopicKey::Credential(0, pool_a.clone()),
                pool_rewards: vec![(pool_b.clone(), 9)],
            },
            crate::node::n2c_query::types::NonMyopicRewardEntry {
                key: NonMyopicKey::Credential(1, script),
                pool_rewards: vec![],
            },
            crate::node::n2c_query::types::NonMyopicRewardEntry {
                key: NonMyopicKey::Coin(100),
                pool_rewards: vec![(pool_a, 3)],
            },
        ];
        assert_eq!(
            hex::encode(
                crate::node::n2c_query::encoding::encode_query_result_payload(
                    &QueryResult::NonMyopicMemberRewards(entries)
                )
            ),
            hex::encode(reply)
        );
    }
}
