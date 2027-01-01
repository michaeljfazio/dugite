//! N2C LocalStateQuery response building.
//!
//! Contains `QueryConstants::state_of()`, which assembles the `NodeStateSnapshot` a local
//! client acquires (`super::local_state` says when it is built), as well as
//! `build_era_summaries_with()` for `GetEraHistory` responses.

use std::sync::{Arc, OnceLock};

use dugite_ledger::state::RewardUpdateInputs;

use super::n2c_query::types::PossibleRewardUpdateSnapshot;
use dugite_primitives::era::Era;

// ─── Arithmetic helpers ───────────────────────────────────────────────────────

/// The N2C `GetGenesisConfig` snapshot of a Shelley genesis. The active slots coefficient is the
/// genesis's own exact ratio (never a constant), as `sgActiveSlotsCoeff` is in Haskell.
pub(crate) fn genesis_config_snapshot(
    g: &crate::genesis::ShelleyGenesis,
) -> super::n2c_query::GenesisConfigSnapshot {
    use super::n2c_query::{GenesisConfigSnapshot, ShelleyPParamsSnapshot};
    let gp = &g.protocol_params;
    let (a0_num, a0_den) = (gp.a0.numerator(), gp.a0.denominator());
    let (rho_num, rho_den) = (gp.rho.numerator(), gp.rho.denominator());
    let (tau_num, tau_den) = (gp.tau.numerator(), gp.tau.denominator());
    let (asc_num, asc_den) = (
        g.active_slots_coeff.numerator(),
        g.active_slots_coeff.denominator(),
    );
    GenesisConfigSnapshot {
        system_start: g.system_start.clone(),
        network_magic: g.network_magic as u32,
        network_id: if g.network_id == "Mainnet" { 1 } else { 0 },
        active_slots_coeff_num: asc_num,
        active_slots_coeff_den: asc_den,
        security_param: g.security_param,
        epoch_length: g.epoch_length,
        slots_per_kes_period: g.slots_per_k_e_s_period,
        max_kes_evolutions: g.max_k_e_s_evolutions,
        slot_length_micros: g.slot_length.as_micros(),
        update_quorum: g.update_quorum,
        max_lovelace_supply: g.max_lovelace_supply,
        protocol_params: ShelleyPParamsSnapshot {
            min_fee_a: gp.min_fee_a,
            min_fee_b: gp.min_fee_b,
            max_block_body_size: gp.max_block_body_size as u32,
            max_tx_size: gp.max_tx_size as u32,
            max_block_header_size: gp.max_block_header_size as u16,
            key_deposit: gp.key_deposit,
            pool_deposit: gp.pool_deposit,
            e_max: gp.e_max as u32,
            n_opt: gp.n_opt as u16,
            a0_num,
            a0_den,
            rho_num,
            rho_den,
            tau_num,
            tau_den,
            d_num: gp.decentralisation_param.numerator(),
            d_den: gp.decentralisation_param.denominator(),
            extra_entropy: gp.extra_entropy.0.hash().map(|h| h.as_ref().to_vec()),
            protocol_version_major: gp.protocol_version.major,
            protocol_version_minor: gp.protocol_version.minor,
            min_utxo_value: gp.min_u_tx_o_value,
            min_pool_cost: gp.min_pool_cost,
        },
        gen_delegs: g.gen_delegs_entries(),
    }
}

/// Convert a Credential to (type, hash_bytes) for vote maps.
/// Returns (0, hash_28) for VerificationKey, (1, hash_28) for Script.
pub(crate) fn credential_to_bytes(
    cred: &dugite_primitives::credentials::Credential,
) -> (u8, Vec<u8>) {
    match cred {
        dugite_primitives::credentials::Credential::VerificationKey(h) => (0, h.as_ref().to_vec()),
        dugite_primitives::credentials::Credential::Script(h) => (1, h.as_ref().to_vec()),
    }
}

/// Truncate a padded `Hash32` key back to 28 bytes for N2C wire encoding.
///
/// The ledger uses `Hash32` (32 bytes) as HashMap keys for stake credentials,
/// DRep credential hashes, committee credential hashes, and pool voter keys.
/// These are Blake2b-224 (28-byte) hashes that were zero-padded to 32 bytes
/// to enable use as uniform HashMap keys (see `Hash28::to_hash32_padded()`).
///
/// The Cardano N2C wire format expects 28 bytes for all credential/pool-ID
/// hashes.  Sending 32 bytes causes cardano-cli to reject the response with
/// "hash bytes wrong size, expected 28 but got 32".
///
/// Only call this on `Hash32` values that are known to be padded 28-byte
/// hashes (credentials, pool IDs, DRep keys).  Do NOT call it on genuine
/// 32-byte hashes such as transaction IDs, block hashes, or VRF key hashes.
#[inline]
fn hash32_padded_to_28_bytes(h: &dugite_primitives::hash::Hash32) -> Vec<u8> {
    h.as_ref()[..28].to_vec()
}

/// The hash in a padded 28-byte hash, by value. The lists with an entry for every account hold
/// their hashes in this form: a `Vec` for each would take 56 bytes where 28 do.
fn first_28_bytes(h: &dugite_primitives::hash::Hash32) -> [u8; 28] {
    let mut hash = [0; 28];
    hash.copy_from_slice(&h.as_ref()[..28]);
    hash
}

/// Split a credential key written by `Credential::to_typed_hash32` (or by
/// `haskell_credential_to_hash32` / `reward_account_to_hash`, which match it)
/// into the wire `Credential`'s `(tag, hash28)`: `0` = KeyHashObj,
/// `1` = ScriptHashObj.
///
/// Byte 28 IS the credential type. Every ledger map keyed by a stake
/// credential (`reward_accounts`, `delegations`, `vote_delegations`, each
/// DRep's `delegs`, the mark/set/go snapshots) is keyed this way, so the type
/// is read from the key itself. It used to be dropped (`drepDelegs` wrote every
/// delegator as `[0, hash]`), or looked up in `certs.script_stake_credentials`,
/// which forgets a credential the moment it deregisters — a frozen snapshot
/// still holding it then reported a script credential as a key.
fn typed_hash32_to_credential(h: &dugite_primitives::hash::Hash32) -> (u8, [u8; 28]) {
    (u8::from(h.as_ref()[28] == 0x01), first_28_bytes(h))
}

/// Order one credential's `rs` entries (#1071) the way Haskell's `Set Reward`
/// does: leader before member, then ascending pool id.
///
/// Matches `dugite_ledger::state::reward_pulser::RewardEntry::ord_key`
/// exactly — `is_member = false` (LeaderReward) sorts before `true`
/// (MemberReward), so ascending on `is_member` directly is correct.
/// Extracted (rather than left inline) so this can be unit-tested
/// independently of a full `LedgerState`/`update_query_state` fixture.
fn sort_reward_wire_entries(entries: &mut [crate::node::n2c_query::types::RewardWireEntry]) {
    entries.sort_by(|a, b| (a.is_member, &a.pool_id).cmp(&(b.is_member, &b.pool_id)));
}

/// Order `rs`'s OUTER credential keys (#1071 follow-up) the way Haskell's
/// derived `Ord Credential` does — mirroring
/// `dugite_primitives::credentials::Credential::cmp_ledger` for these
/// already-typed-`Hash32` keys, since reconstructing a `Credential` just to
/// call that comparator would be a pointless round-trip.
///
/// Each key is 32 bytes: `0..28` is the raw credential hash,
/// `28` is `Credential::to_typed_hash32()`'s discriminator (`0` = KeyHashObj,
/// `1` = ScriptHashObj). `ScriptHashObj` is `Credential`'s FIRST data
/// constructor upstream, so the derived `Ord` puts every `ScriptHashObj`
/// BEFORE every `KeyHashObj` — the opposite of the numeric discriminator —
/// and only THEN breaks ties on the hash. A plain `Vec<u8>`/byte-string
/// compare gets both of these backwards: it compares the hash FIRST (byte 28
/// only breaks a tie that real distinct hashes never produce) and, on the
/// rare occasion it did decide anything by byte 28, would rank key(0) before
/// script(1) — numeric order, not constructor-declaration order.
fn sort_reward_wire_credentials(
    rs: &mut [(Vec<u8>, Vec<crate::node::n2c_query::types::RewardWireEntry>)],
) {
    rs.sort_by(|a, b| {
        // rank: ScriptHashObj (byte28 == 1) -> 0 (sorts first); KeyHashObj
        // (byte28 == 0) -> 1 (sorts second).
        let rank = |cred: &Vec<u8>| u8::from(cred[28] == 0);
        rank(&a.0)
            .cmp(&rank(&b.0))
            .then_with(|| a.0[..28].cmp(&b.0[..28]))
    });
}

/// The `drepExpiry` value that `GetDRepState` must report for one DRep.
///
/// Two distinct things are going on, and dugite previously did neither (#912).
///
/// **1. The stored expiry is the answer — never recompute it.**
/// `DRepRegistration::drep_expiry` mirrors Haskell's `drepExpiry` and is
/// maintained by every rule that may move it: `ConwayRegDRep` and
/// `ConwayUpdateDRep` (`Conway.Rules.GovCert`, via `computeDRepExpiry`) and
/// `updateVotingDRepExpiries` (`Conway.Rules.Certs`). Deriving the answer from
/// `registered_epoch + drep_activity` instead — as this query used to — pins
/// the reported expiry to registration time, so an `UpdateDRep` certificate or
/// a cast vote never moves it. It is also simply undefined on a
/// Haskell-snapshot import, where `registered_epoch` is not carried in the
/// snapshot and is stored as epoch 0.
///
/// **2. The dormant refund is applied at *query* time, not in the state.**
/// `queryDRepState` (cardano-ledger-api `Cardano.Ledger.Api.State.Query`)
/// returns the DRep map through `Conway.updateDormantDRepExpiry (nes ^. nesELL)`
/// applied to a **copy** of the `VState`:
///
/// ```haskell
/// queryDRepState nes creds
///   | null creds = updateDormantDRepExpiry' vState ^. vsDRepsL
///   | otherwise = updateDormantDRepExpiry' vStateFiltered ^. vsDRepsL
///   where
///     updateDormantDRepExpiry' = Conway.updateDormantDRepExpiry (nes ^. nesELL)
/// ```
///
/// So the epochs a DRep spent in a quiet-governance window are added back for
/// reporting purposes even though the ledger has not (yet) refunded them — the
/// in-state refund only happens when a proposal-carrying tx arrives
/// (`updateDormantDRepExpiries`). Between the dormant period starting and the
/// next proposal, the stored value is `num_dormant_epochs` lower than what
/// `cardano-cli query drep-state` prints.
///
/// The `actual < current_epoch` guard is Haskell's, verbatim: a DRep that is
/// already expired even after the refund is not revived by it.
///
/// ```haskell
/// updateExpiry =
///   drepExpiryL %~ \currentExpiry ->
///     let actualExpiry = binOpEpochNo (+) numDormantEpochs currentExpiry
///      in if actualExpiry < currentEpoch then currentExpiry else actualExpiry
/// ```
///
/// This is a reporting-only adjustment: it must NOT be written back into the
/// ledger state, or the refund would be applied twice. Only `GetDRepState` makes
/// it; the replies that carry the ledger state itself have the stored expiry.
pub(crate) fn query_drep_expiry(
    stored: u64,
    num_dormant_epochs: u64,
    current_epoch: dugite_primitives::EpochNo,
) -> u64 {
    let actual = stored.saturating_add(num_dormant_epochs);
    if actual < current_epoch.0 {
        stored
    } else {
        actual
    }
}

/// `calculatePoolDistr'` over one snapshot: every pool with at least one
/// delegator, zero-stake delegators included (`State/SnapShots.hs` L650-660,
/// `guard (spssNumDelegators spss > 0)`), plus the clamped total active stake.
pub(crate) fn build_pool_distr(
    snap: &dugite_ledger::state::StakeSnapshot,
    dijkstra: bool,
) -> (Vec<crate::node::n2c_query::types::PoolDistrEntry>, u128) {
    // `spssNumDelegators`, from the pool's unfiltered delegator set:
    // a pool whose delegators all hold zero stake is still in
    // PoolDistr (at stake 0), a pool with no delegator is not.
    let delegators = &snap.pool_num_delegators;
    // `ssTotalActiveStake` of the snapshot — the denominator of
    // every ratio below and the `pdTotalActiveStake` field.
    let total = snap.total_active_stake();
    let mut entries: Vec<crate::node::n2c_query::types::PoolDistrEntry> = snap
        .pool_distr()
        .map(
            |(pool_id, stake, reg)| crate::node::n2c_query::types::PoolDistrEntry {
                pool_id: pool_id.as_ref().to_vec(),
                stake: stake.0,
                vrf_keyhash: reg.vrf_keyhash.as_ref().to_vec(),
                delegator_count: delegators.get(pool_id).copied().unwrap_or(0),
                bls_key: dijkstra.then(|| reg.bls_key.clone()),
            },
        )
        .collect();
    // `VMap.toMap` yields ascending key order; the response is a
    // CBOR map, so a stable order keeps it byte-comparable.
    entries.sort_by(|a, b| a.pool_id.cmp(&b.pool_id));
    // See the note above: NonZero at construction.
    (entries, total.max(1))
}

/// Every registered pool with its live stake and number of delegators, and the total
/// stake its share is of: `currentSnapshot` and `getTotalStake` (cardano-ledger
/// 8af7a3a915, `Shelley/API/Wallet.hs` L205-209, L261-268). With them the live
/// `ssTotalActiveStake`, which `poolsByTotalStakeFraction` (L185-202) reports.
///
/// A delegator's stake is its UTxO stake plus its reward balance. One that holds
/// nothing still counts as a delegator.
fn build_live_stake_pools(
    ls: &dugite_ledger::LedgerState,
) -> (Vec<super::n2c_query::StakePoolSnapshot>, u128) {
    let certs = &ls.certs;
    let stake_of = |account: &dugite_primitives::hash::Hash32| {
        let of_outputs = certs.stake_distribution.stake_map.get(account);
        let balance = certs.reward_accounts.get(account);
        let of_outputs = of_outputs.map_or(0, |stake| stake.0);
        of_outputs.wrapping_add(balance.map_or(0, |balance| balance.0))
    };
    // `sumAllActiveStake` (`State/Stake.hs` L157-159): the stake of every account with a
    // delegation. It does not ask whether the pool is registered.
    let accounts = certs.delegations.keys();
    let total_active_stake = accounts.map(|account| u128::from(stake_of(account))).sum();
    // Pool -> (stake, delegators), of the accounts that it lists. One that delegates to none has no
    // active stake.
    let mut pools: std::collections::HashMap<dugite_primitives::hash::Hash28, (u64, u64)> =
        std::collections::HashMap::new();
    for (pool, account) in certs.unusual.listed_by_pools(certs.delegations.iter()) {
        let (stake, delegators) = pools.entry(pool).or_default();
        if certs.delegations.contains_key(&account) {
            *stake = stake.wrapping_add(stake_of(&account));
        }
        *delegators += 1;
    }

    // `getTotalStake` is `circulation`: maxLovelaceSupply MINUS RESERVES ONLY.
    // Treasury is NOT subtracted (verified numerically against cardano-node
    // 11.0.1: pool/(maxSupply-reserves) reproduces its fraction exactly,
    // pool/(maxSupply-reserves-treasury) does not). The same derivation is
    // already used by the non-myopic reward handler.
    //
    // This is the denominator `poolsByTotalStakeFraction` divides by; total
    // ACTIVE stake is NOT it, which is why every pool on a fully-delegated
    // chain used to report ~1.0 (#905).
    let total_circulation = ls.max_lovelace_supply.saturating_sub(ls.epochs.reserves.0);
    let pools = ls
        .certs
        .pool_params
        .iter()
        .map(|(pool_id, reg)| {
            let (stake, delegator_count) = pools.get(pool_id).copied().unwrap_or_default();
            super::n2c_query::StakePoolSnapshot {
                pool_id: pool_id.as_ref().to_vec(),
                stake,
                vrf_keyhash: reg.vrf_keyhash.as_ref().to_vec(),
                total_circulation,
                delegator_count,
                bls_key: reg.bls_key.clone(),
            }
        })
        .collect();
    (pools, total_active_stake)
}

/// Build a `SnapshotStakeData` from a single `StakeSnapshot`.
///
/// Each credential is split by [`typed_hash32_to_credential`]: bytes `0..28`
/// are the hash and byte 28 is the credential type. The type used to come from
/// the live ledger's `script_stake_credentials` set, on the assumption that
/// types are stable once registered. They are, but membership is not: a
/// credential that deregistered after the snapshot was taken left the set and
/// was then reported as a key credential.
fn build_snapshot_stake_data(
    snap: &dugite_ledger::state::StakeSnapshot,
) -> super::n2c_query::SnapshotStakeData {
    use super::n2c_query::types::LeiosSnapshotPart;
    use super::n2c_query::{PoolSnapshotEntry, SnapshotStakeData};

    // activeStake: credential -> (stake, delegated pool). Only DELEGATED credentials
    // appear: an undelegated credential has no `swdDelegation` to carry.
    let mut stake_entries = Vec::with_capacity(snap.stake_distribution.len());
    for (cred_hash, lovelace) in snap.stake_distribution.iter() {
        let Some(pool_id) = snap.delegations.get(cred_hash) else {
            continue;
        };
        // The type is byte 28 of the snapshot's own key. The live
        // `script_stake_credentials` set is NOT a substitute: it drops a
        // credential on deregistration, while the frozen snapshot keeps it.
        let (cred_type, hash28) = typed_hash32_to_credential(cred_hash);
        stake_entries.push((cred_type, hash28, lovelace.0, pool_id.0));
    }

    // The ratio denominator is the snapshot's TOTAL active stake, summed over pools —
    // the same total `pdTotalActiveStake` reports.
    let total_active = snap.total_active_stake();

    let pool_entries: Vec<PoolSnapshotEntry> = snap
        .pool_params
        .iter()
        .map(|(pool_id, reg)| {
            let stake = snap.pool_stake.get(pool_id).map(|l| l.0).unwrap_or(0);
            let (ratio_num, ratio_den) = crate::node::n2c_query::reduced(stake, total_active);
            let (margin_num, margin_den) = crate::node::n2c_query::reduced(
                reg.margin_numerator,
                reg.margin_denominator.into(),
            );
            let margin_den = margin_den as u64;

            // `spssNumDelegators` and `spssSelfDelegatedOwners` come from the pool's
            // UNFILTERED delegator set (`State/SnapShots.hs` L241, L256-257), which
            // includes delegators holding no stake. `snap.delegations` is the
            // NonZero `ActiveStake` half and cannot answer either, so SNAP stores
            // both (`pool_num_delegators`, `pool_self_delegated_owners`).
            let num_delegators = snap.pool_num_delegators.get(pool_id).copied().unwrap_or(0);
            let mut self_delegated_owners: Vec<Vec<u8>> = Vec::new();
            let mut self_delegated_owners_stake = 0u64;
            for owner in snap
                .pool_self_delegated_owners
                .get(pool_id)
                .map(|v| v.as_slice())
                .unwrap_or(&[])
            {
                let owner_stake = snap
                    .stake_distribution
                    .get(&owner.to_hash32_padded())
                    .map(|l| l.0)
                    .unwrap_or(0);
                self_delegated_owners_stake = self_delegated_owners_stake.wrapping_add(owner_stake);
                self_delegated_owners.push(owner.as_ref().to_vec());
            }
            // Sets are ordered on the wire.
            self_delegated_owners.sort_unstable();

            // accountId is the reward account's CREDENTIAL, not the address: a reward
            // address is `header || hash28`, and bit 4 of the header distinguishes a
            // script credential from a key credential.
            let ra = &reg.reward_account;
            let (account_is_script, account_hash28) = if ra.len() >= 29 {
                ((ra[0] & 0x10) != 0, ra[1..29].to_vec())
            } else if ra.len() == 28 {
                (false, ra.clone())
            } else {
                (false, vec![0u8; 28])
            };

            PoolSnapshotEntry {
                pool_id: pool_id.as_ref().to_vec(),
                stake,
                ratio_num,
                ratio_den,
                self_delegated_owners,
                self_delegated_owners_stake,
                vrf_keyhash: reg.vrf_keyhash.as_ref().to_vec(),
                pledge: reg.pledge.0,
                cost: reg.cost.0,
                margin_num,
                margin_den,
                num_delegators,
                account_is_script,
                account_hash28,
                bls_key: reg.bls_key.clone(),
            }
        })
        .collect();

    SnapshotStakeData {
        epoch: snap.epoch.0,
        stake_entries,
        pool_entries,
        leios: LeiosSnapshotPart {
            committee_size: snap.leios_committee_size,
            max_key_age: snap.leios_max_key_age,
            committee: snap.leios_committee().to_vec(),
        },
    }
}

/// Build the `GetDRepState` (tag 25) entries from the ledger.
///
/// Each delegator keeps its credential TYPE, read from byte 28 of its key
/// ([`typed_hash32_to_credential`]); the encoder puts
/// the set in `Credential`'s ledger order.
pub(crate) fn build_drep_snapshots(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::DRepSnapshot> {
    let dreps = ls.gov.governance.dreps.iter();
    dreps
        .map(|(hash, drep)| drep_snapshot(hash, drep))
        .collect()
}

/// `psDRepState` of the frozen pulser: `dpDRepState`, which is `vsDReps` as the
/// boundary left it (cardano-ledger 8af7a3a915a2, `Conway/Governance.hs`
/// `setFreshDRepPulsingState`). The expiry is the stored one: the dormant refund
/// belongs to `queryDRepState` alone. Empty without a pulser.
fn build_pulser_drep_state(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::DRepSnapshot> {
    ls.gov
        .governance
        .pulsing_snapshot()
        .iter()
        .flat_map(|snap| snap.drep_state.iter())
        .map(|(hash, drep)| drep_snapshot(hash, drep))
        .collect()
}

fn drep_snapshot(
    hash: &dugite_primitives::hash::Hash32,
    drep: &dugite_ledger::state::DRepRegistration,
) -> crate::node::n2c_query::DRepSnapshot {
    crate::node::n2c_query::DRepSnapshot {
        // DRep hash keys are Hash32 padded from 28-byte credential hashes.
        credential_hash: hash32_padded_to_28_bytes(hash),
        // DRepRegistration stores the full Credential enum, so we can derive the type
        // directly: 0 = VerificationKey (KeyHashObj), 1 = Script (ScriptHashObj).
        credential_type: drep.credential.is_script() as u8,
        deposit: drep.deposit.0,
        anchor_url: drep.anchor.as_ref().map(|a| a.url.clone()),
        anchor_hash: drep.anchor.as_ref().map(|a| a.data_hash.as_ref().to_vec()),
        expiry_epoch: drep.drep_expiry.0,
        // `drepDelegs`, which the DRep keeps beside what the accounts say.
        delegators: drep.delegs.iter().map(typed_hash32_to_credential).collect(),
    }
}

/// `rsEnactState`'s constitution and roots. Without a pulser this is
/// `mkEnactState` of the governance state, as the translation into Conway sets it
/// (cardano-ledger 8af7a3a915a2, `Conway/Translation.hs` L76-84).
fn build_enact_state(
    ls: &dugite_ledger::LedgerState,
) -> crate::node::n2c_query::types::EnactStateSnapshot {
    let gov = &ls.gov.governance;
    let (constitution, roots) = match gov.ratify_plan().map(|p| &p.enact_state) {
        Some(ens) => {
            let r = &ens.prev_gov_action_ids;
            (
                ens.constitution.as_ref(),
                [&r.pparam, &r.hard_fork, &r.committee, &r.constitution],
            )
        }
        None => (
            gov.constitution.as_ref(),
            [
                &gov.enacted_pparam_update,
                &gov.enacted_hard_fork,
                &gov.enacted_committee,
                &gov.enacted_constitution,
            ],
        ),
    };
    crate::node::n2c_query::types::EnactStateSnapshot {
        constitution_url: constitution.map_or_else(String::new, |c| c.anchor.url.clone()),
        constitution_hash: constitution
            .map_or_else(|| vec![0u8; 32], |c| c.anchor.data_hash.as_ref().to_vec()),
        constitution_script: constitution
            .and_then(|c| c.script_hash.as_ref())
            .map(|h| h.as_ref().to_vec()),
        prev_gov_action_ids: roots.map(|root| {
            root.as_ref()
                .map(|id| (id.transaction_id.as_ref().to_vec(), id.action_index))
        }),
    }
}

/// `psProposals`: the frozen candidates, with the votes as of the freeze. Empty
/// without a pulser.
fn build_frozen_proposals(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::ProposalSnapshot> {
    ls.gov
        .governance
        .pulsing_snapshot()
        .map_or_else(Vec::new, |snap| {
            build_proposal_snapshot_list(
                &snap.proposals,
                &snap.votes_by_action,
                snap.enacted_pparam_update.as_ref(),
                snap.enacted_hard_fork.as_ref(),
                snap.enacted_committee.as_ref(),
                snap.enacted_constitution.as_ref(),
            )
        })
}

/// `rsEnacted`: the actions the pulser's result enacts at the next boundary, as
/// the `GovActionState`s it ran over (`rsEnactedL %~ (Seq.:|> gas)`,
/// `Conway/Rules/Ratify.hs` L346-355), so with the votes as of the freeze. Empty
/// without a pulser.
fn build_ratify_enacted(
    ls: &dugite_ledger::LedgerState,
) -> Vec<(
    crate::node::n2c_query::ProposalSnapshot,
    crate::node::n2c_query::GovActionId,
)> {
    let gov = &ls.gov.governance;
    let (Some(snap), Some(plan)) = (gov.pulsing_snapshot(), gov.ratify_plan()) else {
        return Vec::new();
    };
    plan.enacted
        .iter()
        .filter_map(|id| snap.proposals.get(id).map(|state| (id, state)))
        .map(|(id, state)| {
            let gov_id = crate::node::n2c_query::GovActionId {
                tx_id: id.transaction_id.as_ref().to_vec(),
                action_index: id.action_index,
            };
            (proposal_snapshot(id, state, &snap.votes_by_action), gov_id)
        })
        .collect()
}

/// The deposit a registered pool paid when it registered: Haskell's `spsDeposit`, which a
/// re-registration never changes (cardano-ledger rev 95b369053fd3, `Shelley/Rules/Pool.hs`
/// L275 and L296-305).
///
/// Every registered pool has an entry in `pool_deposits`: POOL records it on first
/// registration, `seed_genesis_pool` records it for genesis pools, and startup's
/// `repair_missing_pool_deposits` fills any gap in a restored state (with `0` for a pool that
/// is not a genesis pool). A missing entry is therefore corrupt state. It reads as `0`, the
/// value that repair writes for such a pool, and never as today's `ppPoolDeposit`, which would
/// invent a deposit the ledger does not hold. `GetPoolState` and the debug ledger-state dump
/// both read deposits through here, so they cannot disagree.
pub(crate) fn pool_own_deposit(
    ls: &dugite_ledger::state::LedgerState,
    pool_id: &dugite_primitives::hash::Hash28,
) -> u64 {
    ls.certs.pool_deposits.get(pool_id).copied().unwrap_or(0)
}

/// The deposit a registered stake credential left when it registered: Haskell's
/// `casDeposit`, held INSIDE the account entry. Every `ConwayAccountState` constructor
/// carries it ("Deposit amount that was left when staking credential was registered",
/// `eras/conway/impl/src/Cardano/Ledger/Conway/State/Account.hs` L60-88, cardano-ledger
/// rev 95b369053fd3), `registerConwayAccount` takes it as an argument (L306-312), and the
/// account encodes it as its second field (L127-134). So the reply serves the stored
/// amount, never the current `ppKeyDeposit`.
///
/// dugite keeps the deposit beside the account, in `stake_key_deposits`. Every path that
/// registers an account writes both: the registration certificates
/// (`eras::common::apply_shelley_cert`, `eras::conway::apply_conway_cert`), genesis staking
/// (`seed_genesis_delegation`), the Haskell-snapshot import (zero deposits included), and
/// a snapshot load repairs a missing entry to the `0` the importer used to skip; rewards,
/// refunds and withdrawals only ever credit an account already registered, and a rollback
/// restores both maps from the same block. A registered account without an entry is
/// therefore corrupt state that Haskell cannot represent. It reads as `0`, the amount the
/// ledger itself counts for it (a deregistration refunds `0` and `utxosDeposited` in the
/// same reply excludes it), and never as today's `ppKeyDeposit`, which would invent a
/// deposit the ledger does not hold. `DebugNewEpochState` and `GetStakeDelegDeposits` both
/// read deposits through here, so they cannot disagree.
pub(crate) fn account_own_deposit(
    ls: &dugite_ledger::state::LedgerState,
    credential: &dugite_primitives::hash::Hash32,
) -> u64 {
    ls.certs
        .stake_key_deposits
        .get(credential)
        .copied()
        .unwrap_or(0)
}

/// A pool registration as the query layer carries it.
fn pool_params_snapshot(
    pool_id: &dugite_primitives::hash::Hash28,
    reg: &dugite_ledger::state::PoolRegistration,
) -> crate::node::n2c_query::PoolParamsSnapshot {
    use crate::node::n2c_query::{PoolParamsSnapshot, RelaySnapshot};
    let relays: Vec<RelaySnapshot> = reg
        .relays
        .iter()
        .map(|r| match r {
            dugite_primitives::transaction::Relay::SingleHostAddr { port, ipv4, ipv6 } => {
                RelaySnapshot::SingleHostAddr {
                    port: *port,
                    ipv4: *ipv4,
                    ipv6: *ipv6,
                }
            }
            dugite_primitives::transaction::Relay::SingleHostName { port, dns_name } => {
                RelaySnapshot::SingleHostName {
                    port: *port,
                    dns_name: dns_name.clone(),
                }
            }
            dugite_primitives::transaction::Relay::MultiHostName { dns_name } => {
                RelaySnapshot::MultiHostName {
                    dns_name: dns_name.clone(),
                }
            }
        })
        .collect();
    PoolParamsSnapshot {
        pool_id: pool_id.as_ref().to_vec(),
        vrf_keyhash: reg.vrf_keyhash.as_ref().to_vec(),
        pledge: reg.pledge.0,
        cost: reg.cost.0,
        margin_num: reg.margin_numerator,
        margin_den: reg.margin_denominator,
        reward_account: reg.reward_account.clone(),
        owners: reg.owners.iter().map(|o| o.as_ref().to_vec()).collect(),
        relays,
        metadata_url: reg.metadata_url.clone(),
        metadata_hash: reg.metadata_hash.clone(),
        bls_key: reg.bls_key.clone(),
    }
}

/// What `DebugEpochState`/`DebugNewEpochState` report that no other query
/// does: `DState.dsAccounts`, `PState.psStakePools`/`psVRFKeyHashes`/
/// `psFutureStakePoolParams`, `utxosInstantStake`, `utxosDeposited`,
/// `utxosFees`, `utxosDonation`, `vsNumDormantEpochs`,
/// `dsFutureGenDelegs` and `dsIRewards`.
pub(crate) fn build_ledger_state_detail(
    ls: &dugite_ledger::LedgerState,
) -> crate::node::n2c_query::LedgerStateDetail {
    use crate::node::n2c_query::{
        FutureGenDelegSnapshot, InstantaneousRewardsSnapshot, LedgerAccountEntry,
        LedgerStakePoolState, LedgerStateDetail,
    };
    use dugite_primitives::transaction::DRep;
    use std::collections::HashMap;

    let accounts: Vec<LedgerAccountEntry> = ls
        .certs
        .reward_accounts
        .iter()
        .map(|(cred, balance)| {
            let (credential_type, credential_hash) = typed_hash32_to_credential(cred);
            LedgerAccountEntry {
                credential_type,
                credential_hash,
                balance: balance.0,
                deposit: account_own_deposit(ls, cred),
                pool: ls.certs.delegations.get(cred).map(|p| p.0),
                drep: ls
                    .gov
                    .governance
                    .vote_delegations
                    .get(cred)
                    .map(|d| match d {
                        DRep::KeyHash(h) => (0u8, Some(first_28_bytes(h))),
                        DRep::ScriptHash(h) => (1u8, Some(h.0)),
                        DRep::Abstain => (2u8, None),
                        DRep::NoConfidence => (3u8, None),
                    }),
            }
        })
        .collect();

    // `spsDelegators`.
    let mut delegators: HashMap<dugite_primitives::hash::Hash28, Vec<(u8, [u8; 28])>> =
        HashMap::new();
    let listed = ls
        .certs
        .unusual
        .listed_by_pools(ls.certs.delegations.iter());
    for (pool, cred) in listed {
        delegators
            .entry(pool)
            .or_default()
            .push(typed_hash32_to_credential(&cred));
    }
    let stake_pools: Vec<LedgerStakePoolState> = ls
        .certs
        .pool_params
        .iter()
        .map(|(pool_id, reg)| LedgerStakePoolState {
            params: pool_params_snapshot(pool_id, reg),
            deposit: pool_own_deposit(ls, pool_id),
            delegators: delegators.remove(pool_id).unwrap_or_default(),
        })
        .collect();

    let dreps = ls.gov.governance.dreps.values();
    let drep_deposits: i128 = dreps.map(|d| i128::from(d.deposit.0)).sum();
    let proposals = ls.gov.governance.proposals.values();
    let proposal_deposits: i128 = proposals.map(|p| i128::from(p.procedure.deposit.0)).sum();

    let pending_mir = |rewards: &HashMap<dugite_primitives::hash::Hash32, i128>| {
        let entry = |(cred, coin): (&dugite_primitives::hash::Hash32, &i128)| {
            let (credential_type, credential_hash) = typed_hash32_to_credential(cred);
            (credential_type, credential_hash, *coin)
        };
        rewards.iter().map(entry).collect()
    };
    let (delta_reserves, delta_treasury) = ls.certs.mir_pot_deltas();
    let instantaneous_rewards = InstantaneousRewardsSnapshot {
        reserves: pending_mir(&ls.certs.pending_mir_reserves),
        treasury: pending_mir(&ls.certs.pending_mir_treasury),
        delta_reserves,
        delta_treasury,
    };

    LedgerStateDetail {
        accounts,
        stake_pools,
        vrf_key_hashes: ls
            .certs
            .vrf_key_hashes
            .iter()
            .map(|(vrf, count)| (vrf.as_ref().to_vec(), *count))
            .collect(),
        future_pool_params: ls
            .certs
            .future_pool_params
            .iter()
            .map(|(pool_id, reg)| pool_params_snapshot(pool_id, reg))
            .collect(),
        // The invariant on `InstantStake` is that stake is never zero.
        instant_stake: ls
            .certs
            .stake_distribution
            .stake_map
            .iter()
            .filter(|(_, stake)| stake.0 > 0)
            .map(|(cred, stake)| {
                let (credential_type, credential_hash) = typed_hash32_to_credential(cred);
                (credential_type, credential_hash, stake.0)
            })
            .collect(),
        deposited: ls.certs.unusual.deposits
            + i128::from(ls.certs.total_stake_key_deposits)
            + i128::from(ls.certs.pool_deposits.values().sum::<u64>())
            + drep_deposits
            + proposal_deposits,
        fees: ls.utxo.epoch_fees.0,
        donation: ls.utxo.pending_donations.0,
        num_dormant_epochs: ls.gov.governance.num_dormant_epochs,
        future_gen_delegs: ls
            .future_gen_delegs
            .iter()
            .map(
                |((slot, genesis), (delegate, vrf))| FutureGenDelegSnapshot {
                    slot: *slot,
                    genesis_key_hash: genesis.0,
                    delegate_key_hash: delegate.0,
                    vrf_key_hash: vrf.0,
                },
            )
            .collect(),
        instantaneous_rewards,
        last_tick_slot: ls.tip.point.slot().map_or(0, |slot| slot.0),
        bls_key_hashes: ls.certs.bls_key_hashes.iter().map(|hash| hash.0).collect(),
        last_eb_announcement: ls.last_eb_announcement,
    }
}

/// `NonMyopic` as the query layer carries it: likelihoods in pool-id order (a key-ordered
/// `VMap` upstream) and the reward pot.
fn non_myopic_snapshot(
    nm: &dugite_ledger::state::non_myopic::NonMyopic,
) -> crate::node::n2c_query::types::NonMyopicSnapshot {
    let mut likelihoods: Vec<(Vec<u8>, Vec<f32>)> = nm
        .likelihoods
        .iter()
        .map(|(pool_id, l)| (pool_id.as_ref().to_vec(), l.0.clone()))
        .collect();
    likelihoods.sort_by(|a, b| a.0.cmp(&b.0));
    crate::node::n2c_query::types::NonMyopicSnapshot {
        likelihoods,
        reward_pot: nm.reward_pot.0,
    }
}

/// The `Complete` arm of `NewEpochState[4]`: the reward update the real boundary will
/// apply, recomputed from the same frozen inputs and sent as the wire sends it.
///
/// `deltaR` and `deltaF` are wire values (`EncCBOR RewardUpdate` writes `invert dr` and
/// `invert df`); see [`crate::node::n2c_query::types::CompletedRewardUpdateSnapshot`].
fn build_completed_reward_update(
    inputs: &RewardUpdateInputs,
    s: &dugite_ledger::state::reward_pulser::RewardSnapShot,
) -> crate::node::n2c_query::types::CompletedRewardUpdateSnapshot {
    let reward_accounts_std: std::collections::HashMap<_, _> = inputs
        .reward_accounts
        .iter()
        .map(|(k, v)| (*k, *v))
        .collect();
    let mut rupd = dugite_ledger::compute_reward_update(
        &inputs.epochs.prev_protocol_params,
        &inputs.epochs.prev_d,
        inputs.epochs.prev_protocol_version_major,
        inputs.epochs.snapshots.go.as_ref(),
        &inputs.epochs.snapshots.bprev_blocks_by_pool,
        inputs.epochs.snapshots.ss_fee,
        inputs.epochs.reserves,
        inputs.epochs.treasury,
        &reward_accounts_std,
        inputs.epochs.rupd_addrs_rew.as_deref(),
        inputs.epoch_length,
        inputs.shelley_transition_epoch,
        inputs.max_lovelace_supply,
        &inputs.epochs.non_myopic,
        Some(s.monetary_step()),
        // The REAL boundary consumes this via `.take()`;
        // cloning here leaves it untouched for that consumer.
        inputs.epochs.rupd_fold.fold.clone(),
    );
    if let Some(non_myopic) = inputs.epochs.frozen_non_myopic() {
        rupd.non_myopic = non_myopic;
    }

    let mut rs: Vec<(Vec<u8>, Vec<crate::node::n2c_query::types::RewardWireEntry>)> = rupd
        .raw_rewards
        .iter()
        .map(|(cred, entries)| {
            let mut wire_entries: Vec<crate::node::n2c_query::types::RewardWireEntry> = entries
                .iter()
                .map(|e| crate::node::n2c_query::types::RewardWireEntry {
                    is_member: e.is_member,
                    pool_id: e.pool_id.as_ref().to_vec(),
                    amount: e.amount,
                })
                .collect();
            sort_reward_wire_entries(&mut wire_entries);
            (cred.as_ref().to_vec(), wire_entries)
        })
        .collect();
    // The outer Map is also key-ordered upstream (a HashMap
    // iterated above would otherwise vary across runs) — by
    // Haskell's `Ord Credential`, NOT a flat byte compare.
    // See `sort_reward_wire_credentials`.
    sort_reward_wire_credentials(&mut rs);

    crate::node::n2c_query::types::CompletedRewardUpdateSnapshot {
        delta_treasury: rupd.delta_treasury,
        delta_reserves: rupd.delta_reserves,
        // Wire `deltaF`: Haskell's `deltaF = invert
        // (toDeltaCoin feesSS)` goes through
        // `encCBOR (invert df)`, so `+feesSS`. `feesSS`
        // is the FROZEN fee pot, i.e. `s.fees`, not a
        // live re-read of `snapshots.ss_fee`.
        delta_fee: crate::node::n2c_query::types::CompletedRewardUpdateSnapshot::wire_delta_fee(
            s.fees.0,
        ),
        rs,
        non_myopic: {
            let mut likelihoods: Vec<(Vec<u8>, Vec<f32>)> = rupd
                .non_myopic
                .likelihoods
                .iter()
                .map(|(pool_id, l)| (pool_id.as_ref().to_vec(), l.0.clone()))
                .collect();
            likelihoods.sort_by(|a, b| a.0.cmp(&b.0));
            crate::node::n2c_query::types::NonMyopicSnapshot {
                likelihoods,
                reward_pot: rupd.non_myopic.reward_pot.0,
            }
        },
    }
}

/// `NewEpochState[4]`, `nesRu`, as `DebugNewEpochState` reports it (#1071).
///
/// Query-time only: this reads the SAME frozen inputs the real boundary will use plus a
/// CLONE of the in-flight fold, so it is pure and cannot affect what the boundary itself
/// later computes. `compute_reward_update` is the ONE implementation of this arithmetic —
/// reusing it here rather than re-deriving deltaT/deltaR/rs is what keeps this query from
/// becoming a second, driftable copy (the #932/#938/#985 shape).
fn build_possible_reward_update(
    inputs: &RewardUpdateInputs,
    snap_go: &crate::node::n2c_query::SnapshotStakeData,
    security_param: u64,
) -> crate::node::n2c_query::types::PossibleRewardUpdateSnapshot {
    match &inputs.epochs.rupd_snapshot {
        Some(dugite_ledger::state::reward_pulser::PulsingRewUpdate::Complete(s)) => {
            crate::node::n2c_query::types::PossibleRewardUpdateSnapshot::Complete(Box::new(
                build_completed_reward_update(inputs, s),
            ))
        }
        // The pulser mid-fold. `None` (no pulser yet) is `SNothing`, and
        // so is a `Pulsing` whose inputs are missing
        // (`build_pulsing_reward_update` says when).
        Some(dugite_ledger::state::reward_pulser::PulsingRewUpdate::Pulsing(_)) => {
            build_pulsing_reward_update(inputs, snap_go, security_param).unwrap_or_default()
        }
        None => crate::node::n2c_query::types::PossibleRewardUpdateSnapshot::SNothing,
    }
}

/// The `Pulsing` arm of `nesRu`, from the ledger's own pulser; `None` when the node cannot
/// say what cardano-node would hold, in which case the caller falls back to `SNothing`.
///
/// Every term of the record is frozen when the pulser starts, at the 4k/f mark, and read
/// here from the same frozen inputs the reward computation uses (`pulsing_wire_view`).
/// After a restart or a rollback inside the window the fold is rebuilt at the position the
/// restored state records (`EpochSubState::rupd_pulses`), which is where cardano-node's
/// restored `nesRu` holds it. The arm is withheld rather than guessed only where an input
/// is genuinely missing: a frozen account set that was never kept (a pv<=6 epoch before its
/// capture), or a pool the go snapshot does not carry.
///
/// `poolPs` is the pool's `StakePoolSnapShot` in the `go` snapshot, which is the record
/// `snap_go` already carries for `SnapShots`.
fn build_pulsing_reward_update(
    inputs: &RewardUpdateInputs,
    snap_go: &crate::node::n2c_query::SnapshotStakeData,
    security_param: u64,
) -> Option<crate::node::n2c_query::types::PossibleRewardUpdateSnapshot> {
    use crate::node::n2c_query::types::{
        PossibleRewardUpdateSnapshot, PulsingPoolRewardInfo, PulsingRewardUpdateSnapshot,
        RewardWireEntry,
    };
    use dugite_ledger::state::reward_pulser::PulsingRewUpdate;

    let Some(PulsingRewUpdate::Pulsing(snap)) = inputs.epochs.rupd_snapshot.as_ref() else {
        return None;
    };
    let view =
        dugite_ledger::pulsing_wire_view(&inputs.epochs, &inputs.epochs.prev_d, security_param)?;
    let addrs = snap.free_vars.addrs_rew.as_ref()?;

    let entry = |e: &dugite_ledger::state::reward_pulser::RewardEntry| RewardWireEntry {
        is_member: e.is_member,
        pool_id: e.pool_id.as_ref().to_vec(),
        amount: e.amount,
    };
    let to_i64 = |v: i128| i64::try_from(v).ok();

    let mut pool_reward_info = Vec::with_capacity(view.pools.len());
    for p in &view.pools {
        let pool_ps = snap_go
            .pool_entries
            .iter()
            .find(|e| e.pool_id.as_slice() == p.pool_id.as_ref())?
            .clone();
        pool_reward_info.push(PulsingPoolRewardInfo {
            pool_id: p.pool_id.as_ref().to_vec(),
            relative_stake: (to_i64(p.relative_stake.0)?, to_i64(p.relative_stake.1)?),
            pot: to_i64(p.pot)?,
            pool_ps,
            blocks: p.blocks,
            leader_amount: to_i64(p.leader_amount)?,
        });
    }

    let mut leaders: Vec<(Vec<u8>, Vec<RewardWireEntry>)> = view
        .leaders
        .iter()
        .map(|(cred, entries)| {
            let mut wire: Vec<RewardWireEntry> = entries.iter().map(entry).collect();
            sort_reward_wire_entries(&mut wire);
            (cred.as_ref().to_vec(), wire)
        })
        .collect();
    sort_reward_wire_credentials(&mut leaders);

    let mut recent: std::collections::BTreeMap<Vec<u8>, Vec<RewardWireEntry>> = Default::default();
    for (cred, e) in &view.recent {
        recent
            .entry(cred.as_ref().to_vec())
            .or_default()
            .push(entry(e));
    }
    let mut recent: Vec<_> = recent.into_iter().collect();
    for (_, entries) in &mut recent {
        sort_reward_wire_entries(entries);
    }
    sort_reward_wire_credentials(&mut recent);

    Some(PossibleRewardUpdateSnapshot::Pulsing(Box::new(
        PulsingRewardUpdateSnapshot {
            fees: snap.fees.0,
            rew_prot_ver: snap.protocol_version,
            rew_non_myopic: non_myopic_snapshot(&snap.non_myopic),
            delta_r1: snap.delta_r1.0,
            r: snap.r.0,
            delta_t1: snap.delta_t1.0,
            likelihoods: {
                let mut l: Vec<(Vec<u8>, Vec<f32>)> = snap
                    .likelihoods
                    .iter()
                    .map(|(pool_id, l)| (pool_id.as_ref().to_vec(), l.0.clone()))
                    .collect();
                l.sort_by(|a, b| a.0.cmp(&b.0));
                l
            },
            leaders,
            pulse_size: view.pulse_size,
            addrs_rew: addrs.iter().map(typed_hash32_to_credential).collect(),
            total_stake: snap.free_vars.total_stake,
            fv_prot_ver: snap.free_vars.prot_ver,
            // `startStep` freezes them from the parameters of the epoch that ended
            // (`Shelley/LedgerState/PulsingReward.hs`), which stay until the boundary.
            // Before Dijkstra there is no such margin: `ppMinPoolMarginG` is 0.
            min_pool_cost: inputs.epochs.prev_protocol_params.min_pool_cost.0,
            min_pool_margin: inputs.epochs.prev_protocol_params.dijkstra.as_ref().map_or(
                (0, 1),
                |own| {
                    (
                        own.min_pool_margin.numerator,
                        own.min_pool_margin.denominator,
                    )
                },
            ),
            pool_reward_info,
            balance: view
                .balance
                .iter()
                .map(|(cred, stake, pool)| {
                    let (t, h) = typed_hash32_to_credential(cred);
                    (t, h.to_vec(), *stake, pool.as_ref().to_vec())
                })
                .collect(),
            accum: view
                .accum
                .iter()
                .map(|(cred, e)| (cred.as_ref().to_vec(), entry(e)))
                .collect(),
            recent,
        },
    )))
}

/// `nesRu` of one state for local clients, computed by the first query that asks for it.
///
/// From the 4k/f mark to the end of the epoch it is the whole reward calculation over again,
/// and one query reports it (`DebugNewEpochState`). So a state holds what it is computed from,
/// and every other query is spared it.
#[derive(Clone, Default)]
pub struct LazyRewardUpdate(Arc<RewardUpdateOnce>);

#[derive(Default)]
struct RewardUpdateOnce {
    /// `None` without a pulser: `nesRu` is `SNothing`.
    inputs: Option<RewardUpdateInputs>,
    security_param: u64,
    /// Filled once for all holders of the state. Those that ask meanwhile wait for it, and
    /// if it panics the next one computes it.
    computed: OnceLock<Arc<PossibleRewardUpdateSnapshot>>,
}

impl LazyRewardUpdate {
    fn of(ls: &dugite_ledger::LedgerState, security_param: u64) -> Self {
        LazyRewardUpdate(Arc::new(RewardUpdateOnce {
            inputs: ls.reward_update_inputs(),
            security_param,
            computed: OnceLock::new(),
        }))
    }

    /// `snap_go` is the go snapshot of the same state, which the reply reports as well.
    pub(crate) fn get(
        &self,
        snap_go: &crate::node::n2c_query::SnapshotStakeData,
    ) -> Arc<PossibleRewardUpdateSnapshot> {
        let RewardUpdateOnce {
            inputs,
            security_param,
            computed,
        } = &*self.0;
        let compute = || match inputs {
            Some(inputs) => build_possible_reward_update(inputs, snap_go, *security_param),
            None => PossibleRewardUpdateSnapshot::SNothing,
        };
        computed.get_or_init(|| Arc::new(compute())).clone()
    }

    #[cfg(test)]
    pub(crate) fn already(update: PossibleRewardUpdateSnapshot) -> Self {
        let once = RewardUpdateOnce::default();
        let _ = once.computed.set(Arc::new(update));
        LazyRewardUpdate(Arc::new(once))
    }
}

impl std::fmt::Debug for LazyRewardUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LazyRewardUpdate")
            .field(&self.0.computed.get())
            .finish()
    }
}

/// `GetFilteredDelegationsAndRewardAccounts` rows: one per registered account,
/// each with its credential type from the typed key.
pub(crate) fn build_stake_addresses(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::StakeAddressSnapshot> {
    use crate::node::n2c_query::StakeAddressSnapshot;
    ls.certs
        .reward_accounts
        .iter()
        .map(|(cred_hash, rewards)| {
            let delegated_pool = ls.certs.delegations.get(cred_hash).map(|pool_id| pool_id.0);
            let (credential_type, credential_hash) = typed_hash32_to_credential(cred_hash);
            // `ssActiveStake` holds only accounts delegated to a REGISTERED pool: UTxO stake
            // plus the reward balance.
            let active_stake = ls
                .certs
                .delegations
                .get(cred_hash)
                .filter(|pool_id| ls.certs.pool_params.contains_key(*pool_id))
                .map_or(0, |_| {
                    ls.certs
                        .stake_distribution
                        .stake_map
                        .get(cred_hash)
                        .map_or(0, |l| l.0)
                        + rewards.0
                });
            StakeAddressSnapshot {
                credential_hash,
                credential_type,
                delegated_pool,
                reward_balance: rewards.0,
                active_stake,
            }
        })
        .collect()
}

/// `GetStakeDelegDeposits` rows, credential type from the typed key.
pub(crate) fn build_stake_deleg_deposits(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::StakeDelegDepositEntry> {
    use crate::node::n2c_query::StakeDelegDepositEntry;
    ls.certs
        .reward_accounts
        .keys()
        .map(|cred_hash| {
            let (credential_type, credential_hash) = typed_hash32_to_credential(cred_hash);
            StakeDelegDepositEntry {
                credential_hash,
                credential_type,
                deposit: account_own_deposit(ls, cred_hash),
            }
        })
        .collect()
}

/// `psPoolDistr` of the frozen pulser, in pool-id order. See
/// [`NodeStateSnapshot::spo_voting_stake`].
fn build_spo_voting_stake(ls: &dugite_ledger::LedgerState) -> Vec<(Vec<u8>, u64)> {
    ls.gov
        .governance
        .pulsing_snapshot()
        .iter()
        .flat_map(|snap| snap.pool_distr.individual.iter())
        .map(|(pool, stake)| (pool.as_ref().to_vec(), *stake))
        .collect()
}

/// `GetDRepStakeDistr` rows from the FROZEN pulser's `psDRepDistr` (#950).
/// A script DRep's key has byte 28 = `0x01` and is reported as `DRepScriptHash`.
pub(crate) fn build_drep_stake_distr(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::DRepStakeEntry> {
    use crate::node::n2c_query::DRepStakeEntry;
    let pulser = ls.gov.governance.pulsing_snapshot();
    let mut entries: Vec<DRepStakeEntry> = pulser
        .map(|s| &s.drep_distr)
        .into_iter()
        .flatten()
        .map(|(hash32, stake)| {
            // The key is `DRep::credential_hash32`: byte 28 is `0x01`
            // for `DRepScriptHash`, so a script DRep is `[1, hash]` on
            // the wire. This was hard-coded to `0` (`DRepKeyHash`).
            let (drep_type, drep_hash) = typed_hash32_to_credential(hash32);
            DRepStakeEntry {
                drep_type,
                drep_hash: Some(drep_hash.to_vec()),
                stake: *stake,
            }
        })
        .collect();
    // Haskell keeps both predefined DReps in the SAME `psDRepDistr` map
    // and does not special-case them (`addToDRepDistr` takes
    // `updatedDistr` unconditionally for both), so emit them alongside.
    // Emitted only when something actually delegates to them.
    // `psDRepDistr` is one map whose keys are created by
    // `Map.insertWith` per delegating account, so an undelegated
    // predefined DRep is ABSENT — not present with zero. dugite used to
    // pad both in unconditionally, so every reply carried
    // `drep-alwaysAbstain: 0` / `drep-alwaysNoConfidence: 0` where
    // cardano-node returned `{}` (#994).
    if pulser.is_some_and(|s| s.drep_abstain_delegated) {
        entries.push(DRepStakeEntry {
            drep_type: 2,
            drep_hash: None,
            stake: pulser.map_or(0, |s| s.drep_abstain),
        });
    }
    if pulser.is_some_and(|s| s.drep_no_confidence_delegated) {
        entries.push(DRepStakeEntry {
            drep_type: 3,
            drep_hash: None,
            stake: pulser.map_or(0, |s| s.drep_no_confidence),
        });
    }
    entries
}

/// `GetFilteredVoteDelegatees` rows, stake credential type from the typed key.
pub(crate) fn build_vote_delegatees(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::VoteDelegateeEntry> {
    use crate::node::n2c_query::VoteDelegateeEntry;
    use dugite_primitives::transaction::DRep;
    ls.gov
        .governance
        .vote_delegations
        .iter()
        .map(|(stake_cred, drep)| {
            let (drep_type, drep_hash) = match drep {
                // DRep::KeyHash stores the DRep key as Hash32 (padded from 28 bytes).
                DRep::KeyHash(h) => (0u8, Some(first_28_bytes(h))),
                // DRep::ScriptHash stores the script hash as Hash28 (correct size).
                DRep::ScriptHash(h) => (1u8, Some(h.0)),
                DRep::Abstain => (2u8, None),
                DRep::NoConfidence => (3u8, None),
            };
            let (credential_type, credential_hash) = typed_hash32_to_credential(stake_cred);
            VoteDelegateeEntry {
                credential_hash,
                credential_type,
                drep_type,
                drep_hash,
            }
        })
        .collect()
}

/// `GetDRepDelegations` groups. The value sets are put in `Credential`'s ledger
/// order by the encoder.
pub(crate) fn build_drep_delegations(
    ls: &dugite_ledger::LedgerState,
) -> Vec<crate::node::n2c_query::DRepDelegationGroup> {
    use crate::node::n2c_query::{DRepDelegationGroup, DRepKey};
    use dugite_primitives::transaction::DRep;
    use std::collections::BTreeMap;
    // Key DRepKey by (drep_type, drep_hash) so all four DRep variants
    // share one ordering and BTreeMap iteration is deterministic.
    // Key = (drep_type, optional 28-byte drep hash); Value = Vec<(cred_type, cred_hash)>
    type DRepKeyTuple = (u8, Option<Vec<u8>>);
    type CredEntry = (u8, [u8; 28]);
    let mut by_drep: BTreeMap<DRepKeyTuple, Vec<CredEntry>> = BTreeMap::new();
    for (stake_cred, drep) in &ls.gov.governance.vote_delegations {
        let (drep_type, drep_hash) = match drep {
            DRep::KeyHash(h) => (0u8, Some(h.as_ref()[..28].to_vec())),
            DRep::ScriptHash(h) => (1u8, Some(h.as_ref().to_vec())),
            DRep::Abstain => (2u8, None),
            DRep::NoConfidence => (3u8, None),
        };
        by_drep
            .entry((drep_type, drep_hash))
            .or_default()
            .push(typed_hash32_to_credential(stake_cred));
    }
    by_drep
        .into_iter()
        .map(|((drep_type, drep_hash), creds)| {
            // Set order is applied by the encoder
            // (`cmp_ledger_credential`), not here.
            DRepDelegationGroup {
                drep: DRepKey {
                    drep_type,
                    drep_hash,
                },
                credentials: creds,
            }
        })
        .collect()
}

/// Build the committee snapshot served by `GetCommitteeState`.
///
/// `members` iterates committee_expiration (the canonical member list) rather than
/// committee_hot_keys, so that members without hot key authorization
/// (MemberNotAuthorized) are included in the response. `state_only` carries the committee-state
/// entries (hot key authorised, or resigned) of credentials that are not in that list.
pub(crate) fn build_committee_snapshot(
    ls: &dugite_ledger::LedgerState,
) -> crate::node::n2c_query::CommitteeSnapshot {
    use super::n2c_query::{CommitteeMemberSnapshot, CommitteeSnapshot};

    let gov = &ls.gov.governance;

    // One committee-state row for `cold`. `expiry` is `Map.lookup cold comMembers`: `None` for a
    // credential that is not in the live committee.
    let member = |cold: &dugite_primitives::hash::Hash32,
                  expiry: Option<dugite_primitives::time::EpochNo>|
     -> CommitteeMemberSnapshot {
        // `CommitteeMemberResigned (StrictMaybe Anchor)`: the outer `Option` is "resigned", the
        // inner one the anchor the `ResignCommitteeColdKey` certificate carried.
        let resignation = gov.committee_resigned.get(cold);
        let is_resigned = resignation.is_some();
        let hot_key = gov.committee_hot_keys.get(cold);

        // Determine hot credential authorization status:
        // 0 = MemberAuthorized (has hot key), 1 = MemberNotAuthorized, 2 = Resigned
        let hot_status = if is_resigned {
            2
        } else if hot_key.is_some() {
            0
        } else {
            1 // MemberNotAuthorized: no committee-state entry
        };

        CommitteeMemberSnapshot {
            // Committee cold/hot credentials are stored as Hash32 (padded from
            // 28-byte Blake2b-224 hashes). Truncate to 28 bytes for N2C wire format.
            cold_credential: hash32_padded_to_28_bytes(cold),
            // Use the script_committee_credentials set to correctly distinguish
            // key credentials (0) from script credentials (1).
            cold_credential_type: gov.script_committee_credentials.contains(cold) as u8,
            hot_status,
            // `MemberResigned (strictMaybeToMaybe anchor)` (cardano-ledger rev 95b369053fd3,
            // `Api/State/Query.hs` L366).
            resigned_anchor: resignation
                .and_then(Option::as_ref)
                .map(|a| (a.url.clone(), a.data_hash.to_vec())),
            hot_credential: match hot_key {
                Some(hk) if !is_resigned => Some(hash32_padded_to_28_bytes(hk)),
                _ => None,
            },
            // Hot credential type: 0=KeyHash, 1=ScriptHash.
            // Resolved by probing script_committee_hot_credentials with the current
            // hot key hash.  The set is keyed by hot credential hash so that
            // re-authorization with a different hot key is handled naturally: the
            // new hot key either is or is not in the script set independently of
            // any prior authorization for the same cold key.
            hot_credential_type: match hot_key {
                Some(hk) if !is_resigned => gov.script_committee_hot_credentials.contains(hk) as u8,
                _ => 0,
            },
            // MemberStatus: 0=Active, 1=Expired, 2=Unrecognized. Expiry is inclusive: a member
            // is active through its expiry epoch (matches `expire_committee_members` and
            // ratification's `currentEpoch > validUntil` rule). A credential that is not in the
            // live committee is `Unrecognized`, as `mkMaybeMemberState` has it
            // (`Nothing -> Unrecognized`).
            member_status: match expiry {
                Some(e) if ls.epoch.0 > e.0 => 1,
                Some(_) => 0,
                None => 2,
            },
            expiry_epoch: expiry.map(|e| e.0),
        }
    };

    // The live committee is `committee_expiration` (`comMembers`), so members without a hot key
    // (MemberNotAuthorized) are included.
    let members: Vec<CommitteeMemberSnapshot> = gov
        .committee_expiration
        .iter()
        .map(|(cold, expiry)| member(cold, Some(*expiry)))
        .collect();

    // `comStateMembers`: every credential `ConwayAuthCommitteeHotKey` /
    // `ConwayResignCommitteeColdKey` recorded, current member or not. GOVCERT accepts a
    // credential that is only a potential member of a pending `UpdateCommittee`, so the committee
    // state can name credentials the live committee does not.
    let state_only: Vec<CommitteeMemberSnapshot> = gov
        .committee_hot_keys
        .keys()
        .chain(gov.committee_resigned.keys())
        .filter(|cold| !gov.committee_expiration.contains_key(*cold))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|cold| member(cold, None))
        .collect();

    CommitteeSnapshot {
        members,
        state_only,
        threshold: gov
            .committee_threshold
            .as_ref()
            // `csThreshold = strictMaybeToMaybe $ (^. committeeThresholdL) <$> committee`
            // (cardano-ledger 8af7a3a915, `Api/State/Query.hs` L393): no committee, as
            // after `NoConfidence`, has no threshold.
            .map(|r| (r.numerator, r.denominator)),
        current_epoch: ls.epoch.0,
    }
}

// ─── The state a local client acquires ────────────────────────────────────────

/// What a query answers from the genesis and the configuration, which never change while
/// the node runs.
pub(crate) struct QueryConstants {
    system_start: String,
    network_magic: u32,
    security_param: u64,
    slot_length_micros: u64,
    active_slots_coeff: (u64, u64),
    slots_per_kes_period: u64,
    max_kes_evolutions: u64,
    update_quorum: u64,
    max_lovelace_supply: u64,
    genesis_config: Option<super::n2c_query::GenesisConfigSnapshot>,
}

impl QueryConstants {
    /// `default_system_start` is the network's, for a node without a Shelley genesis.
    pub(crate) fn new(
        genesis: Option<&crate::genesis::ShelleyGenesis>,
        default_system_start: String,
        network_magic: u64,
        security_param: u64,
    ) -> Self {
        QueryConstants {
            system_start: genesis.map_or(default_system_start, |g| g.system_start.clone()),
            network_magic: network_magic as u32,
            security_param,
            slot_length_micros: genesis.map_or(1_000_000, |g| g.slot_length.as_micros()),
            active_slots_coeff: genesis.map_or((1, 20), |g| {
                (
                    g.active_slots_coeff.numerator(),
                    g.active_slots_coeff.denominator(),
                )
            }),
            slots_per_kes_period: genesis.map_or(129600, |g| g.slots_per_k_e_s_period),
            max_kes_evolutions: genesis.map_or(62, |g| g.max_k_e_s_evolutions),
            update_quorum: genesis.map_or(5, |g| g.update_quorum),
            max_lovelace_supply: genesis.map_or(45_000_000_000_000_000, |g| g.max_lovelace_supply),
            genesis_config: genesis.map(genesis_config_snapshot),
        }
    }

    /// The state that queries are answered from, for the ledger `ls` and the era history of
    /// the same moment.
    ///
    /// It walks every account, delegation, pool and DRep: about 1.4 s on mainnet's ledger at
    /// epoch 334. So `ls` is a copy ([`LedgerState::clone_for_queries`]) and no lock is held;
    /// `utxo_count` is passed because the copy has no UTxO set. The result has data of its
    /// own. It keeps of `ls` only what [`LazyRewardUpdate`] is computed from.
    ///
    /// [`LedgerState::clone_for_queries`]: dugite_ledger::LedgerState::clone_for_queries
    pub(crate) fn state_of(
        &self,
        ls: &dugite_ledger::LedgerState,
        utxo_count: usize,
        eh: &dugite_consensus::era_history::EraHistory,
    ) -> super::n2c_query::NodeStateSnapshot {
        use super::n2c_query::{
            PoolParamsSnapshot, PoolStakeSnapshotEntry, ProposalSnapshot, StakeSnapshotsResult,
        };

        let known_fork_epoch = ls.known_hard_fork();

        let (stake_pools, total_active_stake) = build_live_stake_pools(ls);

        // `PoolDistr` as GetPoolDistr(2) must answer it (#964).
        //
        // NOT the live map above. `GetPoolDistr2 mPoolIds` is
        //   `calculatePoolDistr' pred (ssStakeSet . esSnapshots $ getEpochState st)`
        // — the FROZEN `set` snapshot — and its ratio is
        //   `spssStakeRatio = spssStake / ssTotalActiveStake`
        // *of that snapshot*, with no rescale to circulation. The circulation
        // rescale belongs to `poolsByTotalStakeFraction` (tag 37), which is a
        // different function over `currentSnapshot` (live instant stake); #905
        // established that for tag 37 and it was then applied to tag 36 as
        // well, which is half of #964.
        //
        // The consequence was operational, not cosmetic: `cardano-cli query
        // leadership-schedule` computes the schedule CLIENT-side and takes σ
        // straight from this answer, so a denominator inflated from active
        // stake to circulation shrinks σ and drops leader slots.
        // CLAMPED AT CONSTRUCTION, not at the encoder.
        //
        // `pdTotalActiveStake` is a `NonZero Coin` upstream, and `calculatePoolDistr'`
        // applies its non-zero fallback when it BUILDS the distribution — so every Haskell
        // consumer, including the leadership-schedule sigma denominator, sees the clamped
        // value, never a raw 0. dugite clamped only in `encode_pool_distr2`, which is
        // equivalent today (when the total is 0 the pool map is empty, so internal readers
        // are vacuous) but stops being equivalent the moment any internal consumer reads
        // the unclamped total. Clamping here keeps the invariant where the value is made.
        let (pool_distr, pool_distr_total_active_stake) = {
            match ls.epochs.snapshots.set.as_ref() {
                None => (Vec::new(), 1),
                Some(snap) => build_pool_distr(snap, ls.era >= Era::Dijkstra),
            }
        };

        let drep_entries = build_drep_snapshots(ls);

        // Build governance proposal snapshots — LIVE view (`GetGovState`'s
        // embedded `ConwayGovState.cgsProposals`, tag 24).
        //
        // ALL governance action types (InfoAction, ParameterChange, HardForkInitiation,
        // UpdateCommittee, NewConstitution, NoConfidence, TreasuryWithdrawals) are stored
        // in governance.proposals by process_proposal().  We faithfully convert every
        // one of them here, carrying the full GovAction enum so the CBOR encoder can
        // reproduce the complete action body on the wire (fixes issue #172).
        //
        // `build_proposal_snapshot_list` is shared with the FROZEN DRep-pulser
        // view built just below for `GetProposals` (tag 31, #922) so the two
        // call sites can never drift in sort/pruning logic.
        let governance_proposals: Vec<ProposalSnapshot> = build_proposal_snapshot_list(
            &ls.gov.governance.proposals,
            &ls.gov.governance.votes_by_action,
            ls.gov.governance.enacted_pparam_update.as_ref(),
            ls.gov.governance.enacted_hard_fork.as_ref(),
            ls.gov.governance.enacted_committee.as_ref(),
            ls.gov.governance.enacted_constitution.as_ref(),
        );

        // Build governance proposal snapshots — FROZEN DRep-pulser view,
        // answered by `GetProposals` (tag 31, #922).
        //
        // Proven Haskell mechanism: `Cardano.Ledger.Api.State.Query.queryProposals`
        // NEVER reads live `cgsProposals`. It reads `dpProposals` (while the
        // pulser is still pulsing) or `psProposals` (once `DRComplete`) from
        // the `DRepPulsingState` — the SAME frozen proposal list in both
        // cases, refreshed exactly once per epoch boundary by
        // `setFreshDRepPulsingState` inside `ConwayEPOCH`'s `epochTransition`.
        // A proposal submitted mid-epoch is therefore invisible to this query
        // until the *next* epoch boundary rotates the pulser, even though the
        // live `governance_proposals` view above (and the ledger itself)
        // already contains it.
        //
        // `ratification_snapshot` is dugite's existing `dpProposals`-equivalent,
        // captured at each epoch boundary for the #903 ratification-input fix
        // (`RatifySignal dpProposals`). Reusing it here means #903 and #922
        // share one source of truth for "what did the pulser last freeze".
        //
        // Without a pulser the answer is empty, as `DRComplete def` is.
        let governance_proposals_frozen = build_frozen_proposals(ls);

        // Build committee snapshot.
        // Iterate committee_expiration (the canonical member list) rather than
        // committee_hot_keys, so that members without hot key authorization
        // (MemberNotAuthorized) are included in the response.
        let committee = build_committee_snapshot(ls);

        // Build stake address snapshots (delegations + rewards).
        // `cred_hash` is a Hash32 padded from a 28-byte stake key hash; truncate to 28 bytes.
        // `pool_id` from `delegations` is a Hash28, already the right size.
        let stake_addresses = build_stake_addresses(ls);

        // Build stake snapshots (mark/set/go)
        let stake_snapshots = {
            // Collect all unique pool IDs across all snapshots
            let mut all_pool_ids = std::collections::BTreeSet::new();
            if let Some(ref snap) = ls.epochs.snapshots.mark {
                all_pool_ids.extend(snap.pool_stake.keys().cloned());
            }
            if let Some(ref snap) = ls.epochs.snapshots.set {
                all_pool_ids.extend(snap.pool_stake.keys().cloned());
            }
            if let Some(ref snap) = ls.epochs.snapshots.go {
                all_pool_ids.extend(snap.pool_stake.keys().cloned());
            }

            let pools: Vec<PoolStakeSnapshotEntry> = all_pool_ids
                .iter()
                .map(|pid| PoolStakeSnapshotEntry {
                    pool_id: pid.as_ref().to_vec(),
                    mark_stake: ls
                        .epochs
                        .snapshots
                        .mark
                        .as_ref()
                        .and_then(|s| s.pool_stake.get(pid))
                        .map(|l| l.0)
                        .unwrap_or(0),
                    set_stake: ls
                        .epochs
                        .snapshots
                        .set
                        .as_ref()
                        .and_then(|s| s.pool_stake.get(pid))
                        .map(|l| l.0)
                        .unwrap_or(0),
                    go_stake: ls
                        .epochs
                        .snapshots
                        .go
                        .as_ref()
                        .and_then(|s| s.pool_stake.get(pid))
                        .map(|l| l.0)
                        .unwrap_or(0),
                })
                .collect();

            let total = |snap: &Option<dugite_ledger::state::StakeSnapshot>| {
                snap.as_ref().map_or(0, |snap| snap.total_active_stake())
            };
            StakeSnapshotsResult {
                pools,
                total_mark_stake: total(&ls.epochs.snapshots.mark),
                total_set_stake: total(&ls.epochs.snapshots.set),
                total_go_stake: total(&ls.epochs.snapshots.go),
            }
        };

        // Build full per-credential snapshot data for DebugNewEpochState (cncli snapshot).
        // Credential types come from the snapshot's own typed keys.
        let of_snapshot = |snap: Option<&dugite_ledger::state::StakeSnapshot>| {
            snap.map(build_snapshot_stake_data).unwrap_or_default()
        };
        let snap_mark = of_snapshot(ls.epochs.snapshots.mark.as_ref());
        let snap_set = of_snapshot(ls.epochs.snapshots.set.as_ref());
        let snap_go = of_snapshot(ls.epochs.snapshots.go.as_ref());

        // Per-pool BlocksMade for NewEpochState [1] (nesBprev) and [2] (nesBcur).
        //
        // These were SWAPPED: the current epoch's counts were reported as [1] and [2]
        // was hardcoded empty, on the reasoning that there was no previous-epoch
        // tracker. cardano-node renders [1] as `blocksBefore` and [2] as
        // `blocksCurrent`, so every consumer read this epoch's block production as last
        // epoch's — and on a fresh chain, where `blocksBefore` must be EMPTY, dugite
        // reported blocks there and nothing in `blocksCurrent`.
        //
        // The ledger holds nesBprev itself (`bprev_blocks_by_pool`), which the reward
        // calculation reads and a Haskell snapshot import fills. The mark snapshot's
        // copy of the ended epoch's counts equals it on a chain dugite applied, but a
        // Haskell mark snapshot carries no block counts.
        let prev_epoch_blocks_by_pool: Vec<(Vec<u8>, u64)> = ls
            .epochs
            .snapshots
            .bprev_blocks_by_pool
            .iter()
            .map(|(pool_id, count)| (pool_id.as_ref().to_vec(), *count))
            .collect();
        let epoch_blocks_by_pool: Vec<(Vec<u8>, u64)> = ls
            .consensus
            .epoch_blocks_by_pool
            .iter()
            .map(|(pool_id, count)| (pool_id.as_ref().to_vec(), *count))
            .collect();

        // Build pool params entries
        let pool_params_entries: Vec<PoolParamsSnapshot> = ls
            .certs
            .pool_params
            .iter()
            .map(|(pool_id, reg)| pool_params_snapshot(pool_id, reg))
            .collect();

        let future_pool_params_entries: Vec<PoolParamsSnapshot> = ls
            .certs
            .future_pool_params
            .iter()
            .map(|(pool_id, reg)| pool_params_snapshot(pool_id, reg))
            .collect();
        // One entry per registered pool, read the same way as the debug ledger-state dump.
        let pool_deposit_entries: Vec<(Vec<u8>, u64)> = ls
            .certs
            .pool_params
            .keys()
            .map(|pool_id| (pool_id.as_ref().to_vec(), pool_own_deposit(ls, pool_id)))
            .collect();

        let ledger_detail = std::sync::Arc::new(build_ledger_state_detail(ls));

        // Build protocol params snapshot for CBOR encoding
        let mut protocol_params = protocol_params_snapshot(&ls.epochs.protocol_params);
        // The current `ppExtraEntropy` (Shelley through Alonzo) lives with the nonces:
        // `ConsensusSubState::extra_entropy`.
        protocol_params.extra_entropy = ls
            .consensus
            .extra_entropy
            .hash()
            .map(|h| h.as_ref().to_vec());
        // `previousPParams`: the params in force before the last enactment.
        let prev_protocol_params = protocol_params_snapshot(&ls.epochs.prev_protocol_params);
        // #994: `nextRatifyState.nextEnactState.ensCurPParams` is the params
        // SEALED INTO THE PULSER at the last boundary, not the live ones. They
        // coincide mid-chain (pparams change only at boundaries, and
        // `setFreshDRepPulsingState` seals them there), so this matters only
        // before the first boundary — where upstream reports the
        // genesis-translated params, i.e. WITHOUT the cost models
        // `alonzoInjectCostModels` writes into `curPParams` from
        // `agExtraConfig.aecCostModels` (#1046; formerly mis-described here as an
        // injected `defaultV2CostModel`, a thing cardano-ledger does not have).
        let ratify_cur_protocol_params =
            match ls.gov.governance.ratify_plan().map(|r| &r.cur_pparams) {
                Some(pp) => protocol_params_snapshot(pp),
                None => prev_protocol_params.clone(),
            };

        // Build stake delegation deposits (registered stake credentials → per-credential deposit).
        // Uses the stored deposit paid at registration time (`account_own_deposit`), which is
        // what Haskell's account holds when key_deposit has since changed.
        let stake_deleg_deposits = build_stake_deleg_deposits(ls);

        // Build DRep stake distribution (DRep -> total delegated stake).
        //
        // Answered from the FROZEN per-epoch snapshot, NOT live state (#950).
        // Haskell's `queryDRepStakeDistr` (cardano-ledger-api State/Query.hs) is
        //
        //     distr = psDRepDistr . fst $ finishedPulserState nes
        //
        // and the pulser's inputs (`dpAccounts`, `dpInstantStake`,
        // `dpDRepState`, `dpProposalDeposits`) are captured ONCE per epoch
        // boundary by `setFreshDRepPulsingState`. Forcing the pulser to
        // completion mid-epoch only folds chunks of that already-captured map;
        // it never re-reads `NewEpochState`. So a mid-epoch vote delegation is
        // invisible until the next boundary — and a credential REGISTERED
        // mid-epoch is not in `dpAccounts` at all, so no amount of pulsing can
        // surface it.
        //
        // This previously recomputed the distribution live on every snapshot
        // build, which over-reported any DRep that had just received a
        // delegation. Architecturally the same mistake as #922, where
        // `GetProposals` served live `cgsProposals` instead of the pulser's
        // frozen `dpProposals`.
        //
        // `drep_distribution_snapshot` + the two predefined-DRep companions are
        // dugite's `psDRepDistr`; they already sum
        // `InstantStake + ProposalDeposits + AccountBalance` per credential
        // (the deposit term was added in #949).
        let drep_stake_distr = build_drep_stake_distr(ls);

        // Build vote delegatee entries.
        // `stake_cred` is a Hash32 padded from a 28-byte stake key hash; truncate to 28 bytes.
        // DRep::KeyHash contains a Hash32 padded from a 28-byte DRep key hash; also truncate.
        // DRep::ScriptHash contains a Hash28 (ScriptHash); already correct size.
        let vote_delegatees = build_vote_delegatees(ls);

        // Build DRep delegation groups for GetDRepDelegations (tag 39, V23+).
        //
        // Wire shape is Map<DRep, Set<Credential Staking>> — the OPPOSITE
        // orientation of FilteredVoteDelegatees (tag 28).  We invert the
        // ledger's stake-cred → DRep map into a DRep → [stake-cred] grouping
        // and produce one DRepDelegationGroup per DRep that has at least one
        // delegator.  Per-DRep credential lists are deterministically sorted
        // (type, hash) for canonical CBOR.
        let drep_delegations = build_drep_delegations(ls);

        // `GetRatifyState` (tag 32) answers with the FROZEN PULSER RESULT — the
        // ratification that WILL be applied at the next boundary — not with
        // what already happened (#988).
        //
        //   queryRatifyState = snd . finishedPulserState
        //
        // dugite previously answered from `last_ratified`/`last_expired`/
        // `last_ratify_delayed`, which record the LAST boundary's outcome: one
        // boundary stale, the same shape and direction as #922 (GetProposals
        // live vs frozen), #950 (GetDRepStakeDistr live vs frozen) and #966
        // (RATIFY reading the live treasury).
        //
        // Without a pulser (before the first Conway boundary) all three are
        // empty: the translation into Conway sets `DRComplete def` over a
        // `RatifyState` with nothing enacted or expired.
        let pulsed = ls.gov.governance.ratify_plan();
        let ratify_enacted = build_ratify_enacted(ls);

        super::n2c_query::NodeStateSnapshot {
            tip: ls.tip.clone(),
            epoch: ls.epoch,
            era: ls.era.to_era_index(),
            block_number: ls.current_block_number(),
            system_start: self.system_start.clone(),
            utxo_count,
            delegations_count: ls.certs.delegations.len(),
            pool_count: ls.certs.pool_params.len(),
            treasury: ls.epochs.treasury.0,
            reserves: ls.epochs.reserves.0,
            // Active DRep count: only DReps whose activity window has not expired.
            // Inactive DReps (active=false) remain registered in the map until
            // explicitly deregistered via UnregDRep, but external tools (Koios,
            // cardano-cli) report only the active count.
            drep_count: ls.gov.governance.active_drep_count(),
            proposal_count: ls.gov.governance.proposals.len(),
            protocol_params,
            prev_protocol_params,
            ratify_cur_protocol_params,
            stake_pools,
            drep_entries,
            pulser_drep_state: build_pulser_drep_state(ls),
            enact_state: build_enact_state(ls),
            governance_proposals,
            governance_proposals_frozen,
            enacted_pparam_update: ls
                .gov
                .governance
                .enacted_pparam_update
                .as_ref()
                .map(|id| (id.transaction_id.as_ref().to_vec(), id.action_index)),
            enacted_hard_fork: ls
                .gov
                .governance
                .enacted_hard_fork
                .as_ref()
                .map(|id| (id.transaction_id.as_ref().to_vec(), id.action_index)),
            enacted_committee: ls
                .gov
                .governance
                .enacted_committee
                .as_ref()
                .map(|id| (id.transaction_id.as_ref().to_vec(), id.action_index)),
            enacted_constitution: ls
                .gov
                .governance
                .enacted_constitution
                .as_ref()
                .map(|id| (id.transaction_id.as_ref().to_vec(), id.action_index)),
            committee,
            // `DState.dsGenDelegs` — the LIVE map, not the genesis file. The two
            // agree on a Conway chain (GenesisKeyDelegation certs are gone), but
            // the ledger's copy is the one that tracks pre-Conway updates.
            gen_delegs: {
                let mut entries: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = ls
                    .genesis_delegates
                    .iter()
                    .map(|(gkey, (dkey, vrf))| {
                        (
                            gkey.as_ref().to_vec(),
                            dkey.as_ref().to_vec(),
                            vrf.as_ref().to_vec(),
                        )
                    })
                    .collect();
                // Haskell encodes this as a `Map`, whose CBOR key order is
                // ascending; the ledger holds it in a `HashMap`.
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                entries
            },
            non_myopic: {
                let mut likelihoods: Vec<(Vec<u8>, Vec<f32>)> = ls
                    .epochs
                    .non_myopic
                    .likelihoods
                    .iter()
                    .map(|(pool_id, l)| (pool_id.as_ref().to_vec(), l.0.clone()))
                    .collect();
                // Upstream holds this in a key-ordered `VMap` and encodes it in
                // that order; the ledger holds a `HashMap`. Without this sort
                // the same node would emit a different byte string for the same
                // state on consecutive runs.
                likelihoods.sort_by(|a, b| a.0.cmp(&b.0));
                crate::node::n2c_query::types::NonMyopicSnapshot {
                    likelihoods,
                    reward_pot: ls.epochs.non_myopic.reward_pot.0,
                }
            },
            // `NewEpochState[4]` — nesRu (#1071).
            possible_reward_update: LazyRewardUpdate::of(ls, self.security_param),
            constitution_url: ls
                .gov
                .governance
                .constitution
                .as_ref()
                .map(|c| c.anchor.url.clone())
                .unwrap_or_default(),
            constitution_hash: ls
                .gov
                .governance
                .constitution
                .as_ref()
                .map(|c| c.anchor.data_hash.as_ref().to_vec())
                .unwrap_or_else(|| vec![0u8; 32]),
            constitution_script: ls
                .gov
                .governance
                .constitution
                .as_ref()
                .and_then(|c| c.script_hash.as_ref().map(|h| h.as_ref().to_vec())),
            stake_addresses,
            stake_snapshots,
            pool_distr,
            pool_distr_total_active_stake,
            ledger_pools: crate::ledger_peers::ledger_pools(ls),
            spo_voting_stake: build_spo_voting_stake(ls),
            snap_mark,
            snap_set,
            snap_go,
            snap_fee: ls.epochs.snapshots.ss_fee.0,
            epoch_blocks_by_pool,
            prev_epoch_blocks_by_pool,
            pool_params_entries,
            future_pool_params_entries,
            pool_deposit_entries,
            pending_retirements: ls
                .certs
                .pending_retirements
                .iter()
                .map(|(pool_id, epoch)| (pool_id.as_ref().to_vec(), epoch.0))
                .collect(),
            pool_deposit: ls.epochs.protocol_params.pool_deposit.0,
            epoch_length: ls.epoch_length,
            slot_length_micros: self.slot_length_micros,
            network_magic: self.network_magic,
            security_param: self.security_param,
            stake_deleg_deposits,
            drep_stake_distr,
            vote_delegatees,
            ledger_detail,
            drep_delegations,
            era_summaries: build_era_summaries_with(ls, eh, known_fork_epoch),
            known_era_transition: known_era_transition(eh)
                .or_else(|| known_fork_epoch.and_then(|e| known_era_end_bound(eh, e))),
            active_slots_coeff_num: self.active_slots_coeff.0,
            active_slots_coeff_den: self.active_slots_coeff.1,
            slots_per_kes_period: self.slots_per_kes_period,
            max_kes_evolutions: self.max_kes_evolutions,
            update_quorum: self.update_quorum,
            max_lovelace_supply: self.max_lovelace_supply,
            ratify_enacted,
            // Same source as `ratify_enacted`: the frozen pulser, not the last
            // applied result (#988).
            ratify_expired: pulsed
                .iter()
                .flat_map(|p| &p.expired)
                .map(|id| super::n2c_query::GovActionId {
                    tx_id: id.transaction_id.as_ref().to_vec(),
                    action_index: id.action_index,
                })
                .collect(),
            // #977: the real `futurePParams` variant, not a constant. The
            // payload is only carried for the variants that have one, so a
            // client can distinguish "nothing queued" from "an update is
            // queued but not yet known".
            future_pparams_tag: match &ls.gov.governance.future_pparams {
                dugite_ledger::state::FuturePParams::NoPParamsUpdate => 0,
                dugite_ledger::state::FuturePParams::DefinitePParamsUpdate(_) => 1,
                dugite_ledger::state::FuturePParams::PotentialPParamsUpdate(_) => 2,
            },
            future_pparams: match &ls.gov.governance.future_pparams {
                dugite_ledger::state::FuturePParams::DefinitePParamsUpdate(pp) => {
                    Some(Box::new(protocol_params_snapshot(pp)))
                }
                dugite_ledger::state::FuturePParams::PotentialPParamsUpdate(Some(pp)) => {
                    Some(Box::new(protocol_params_snapshot(pp)))
                }
                _ => None,
            },
            ratify_delayed: pulsed.is_some_and(|p| p.delayed),
            epoch_nonce: ls.consensus.epoch_nonce.as_ref().to_vec(),
            previous_epoch_nonce: ls.consensus.previous_epoch_nonce.as_ref().to_vec(),
            last_epoch_block_nonce: ls.consensus.last_epoch_block_nonce.as_ref().to_vec(),
            opcert_counters: ls
                .consensus
                .opcert_counters
                .iter()
                .map(|(k, v)| (k.as_ref().to_vec(), *v))
                .collect(),
            evolving_nonce: ls.consensus.evolving_nonce.as_ref().to_vec(),
            candidate_nonce: ls.consensus.candidate_nonce.as_ref().to_vec(),
            lab_nonce: ls.consensus.lab_nonce.as_ref().to_vec(),
            total_active_stake,
            total_rewards: ls.certs.reward_accounts.values().map(|r| r.0).sum(),
            active_delegations: ls.certs.delegations.len() as u64,
            protocol_version_major: ls.epochs.protocol_params.protocol_version_major,
            protocol_version_minor: ls.epochs.protocol_params.protocol_version_minor,
            genesis_config: self.genesis_config.clone(),
        }
    }
}

/// Build era summaries for GetEraHistory responses.
///
/// Converts the HFC `EraHistory` state machine entries into the N2C wire
/// format `EraSummary` types for the `GetInterpreter` query response.
///
/// `known_fork_epoch` is the epoch the ledger's next hard fork starts in when that is KNOWN
/// (`TransitionKnown`, see [`dugite_ledger::LedgerState::known_hard_fork`]); `None` otherwise.
pub(crate) fn build_era_summaries_with(
    ls: &dugite_ledger::LedgerState,
    eh: &dugite_consensus::era_history::EraHistory,
    known_fork_epoch: Option<u64>,
) -> Vec<super::n2c_query::EraSummary> {
    let tip_slot = match &ls.tip.point {
        dugite_primitives::block::Point::Origin => None,
        dugite_primitives::block::Point::Specific(slot, _) => Some(slot.0),
    };
    let summaries = era_history_summaries(eh);
    // The era after the ledger's: where a known fork leads. Only Dijkstra has Peras.
    let next_peras_round_length =
        (ls.era == dugite_primitives::era::Era::Conway).then_some(DIJKSTRA_PERAS_ROUND_LENGTH);
    match known_fork_epoch {
        Some(epoch) => with_known_transition(summaries, epoch, tip_slot, next_peras_round_length),
        None => with_final_era_horizon(summaries, tip_slot),
    }
}

/// `Peras/Params.hs` L241-242: `dijkstraPerasRoundLength = PerasEnabled (PerasRoundLength 90)`.
const DIJKSTRA_PERAS_ROUND_LENGTH: u64 = 90;

/// The era summaries of an `EraHistory`, one per recorded era, as the wire carries them before
/// any horizon is applied. `boundNextPerasRound` is threaded through the eras as `mkUpperBound`
/// does (`History/Summary.hs` L139-146): an era without Peras keeps the start bound's value, one
/// with it advances by `inEraSlots div roundLength`. Only Dijkstra has Peras enabled
/// (`Shelley/Eras.hs` L232; every other era defaults to `NoPerasEnabled`, L141-145).
pub(crate) fn era_history_summaries(
    eh: &dugite_consensus::era_history::EraHistory,
) -> Vec<super::n2c_query::EraSummary> {
    use super::n2c_query::{EraBound, EraSummary};
    let mut round = 0u64;
    eh.to_era_summary_exports()
        .into_iter()
        .map(|e| {
            let peras_round_length = (e.era == dugite_primitives::era::Era::Dijkstra)
                .then_some(DIJKSTRA_PERAS_ROUND_LENGTH);
            let start_round = round;
            let end = e.end.map(|b| {
                round = peras_round_after(start_round, b.slot - e.start_slot, peras_round_length);
                EraBound {
                    slot: b.slot,
                    epoch: b.epoch,
                    time_pico: b.time_pico,
                    next_peras_round: round,
                }
            });
            EraSummary {
                start_slot: e.start_slot,
                start_epoch: e.start_epoch,
                start_time_pico: e.start_time_pico,
                start_next_peras_round: start_round,
                peras_round_length,
                end,
                epoch_size: e.epoch_size,
                slot_length_ms: e.slot_length_ms,
                safe_zone: e.safe_zone,
                genesis_window: e.genesis_window,
            }
        })
        .collect()
}

/// `boundNextPerasRound` of an upper bound `in_era_slots` after a start bound whose value is
/// `start_round` (`mkUpperBound`).
fn peras_round_after(start_round: u64, in_era_slots: u64, round_length: Option<u64>) -> u64 {
    match round_length {
        Some(len) if len > 0 => start_round + in_era_slots / len,
        _ => start_round,
    }
}

/// The bound at the start of `epoch`, for an era that starts at `start`
/// (`mkUpperBound`: whole epochs from the start; the slot, the time and the Peras round follow).
fn era_bound_at_epoch(
    era: &super::n2c_query::EraSummary,
    epoch: u64,
) -> super::n2c_query::EraBound {
    let slots = (epoch - era.start_epoch) * era.epoch_size;
    super::n2c_query::EraBound {
        slot: era.start_slot + slots,
        epoch,
        time_pico: era.start_time_pico
            + u128::from(slots) * u128::from(era.slot_length_ms) * 1_000_000_000,
        next_peras_round: peras_round_after(
            era.start_next_peras_round,
            slots,
            era.peras_round_length,
        ),
    }
}

/// `TransitionKnown epoch` for the final era of an `EraHistory` reply, as `reconstructSummary`
/// builds it (ouroboros-consensus release-5.4.0.1 `HardFork/Combinator/State/Infra.hs`
/// L212-240):
///
/// ```haskell
/// TransitionKnown epoch ->
///   let currentEnd = History.mkUpperBound params currentStart epoch
///       nextStart = currentEnd
///    in NonEmptyCons EraSummary { eraStart = currentStart, eraParams = params
///                               , eraEnd = EraEnd currentEnd }
///         $ NonEmptyOne EraSummary { eraStart = nextStart, eraParams = nextParams
///                                  , eraEnd = applySafeZone nextParams nextStart (boundSlot nextStart) }
/// ```
///
/// The current era ends AT the fork epoch (not at a safe-zone horizon, which can lie past it)
/// and the next era is bounded from its own start. The Shelley-family parameters are the same
/// in every era (`shelleyEraParams genesis`), so the next era copies the current one's. The
/// final era's end is then bounded as `with_final_era_horizon` bounds any open final era, which
/// for the appended era anchors at its start slot.
pub(crate) fn with_known_transition(
    mut summaries: Vec<super::n2c_query::EraSummary>,
    fork_epoch: u64,
    tip_slot: Option<u64>,
    next_peras_round_length: Option<u64>,
) -> Vec<super::n2c_query::EraSummary> {
    use super::n2c_query::EraSummary;
    let Some(last) = summaries.last_mut() else {
        return summaries;
    };
    if last.end.is_some() || last.epoch_size == 0 || fork_epoch <= last.start_epoch {
        return with_final_era_horizon(summaries, tip_slot);
    }
    let end = era_bound_at_epoch(last, fork_epoch);
    let next = EraSummary {
        start_slot: end.slot,
        start_epoch: end.epoch,
        start_time_pico: end.time_pico,
        start_next_peras_round: end.next_peras_round,
        peras_round_length: next_peras_round_length,
        end: None,
        epoch_size: last.epoch_size,
        slot_length_ms: last.slot_length_ms,
        safe_zone: last.safe_zone,
        genesis_window: last.genesis_window,
    };
    last.end = Some(end);
    summaries.push(next);
    with_final_era_horizon(summaries, tip_slot)
}

/// The end of the era history's open final era if it ended at `fork_epoch`: the bound
/// `GetEraStart` answers for the next era when the transition is known.
pub(crate) fn known_era_end_bound(
    eh: &dugite_consensus::era_history::EraHistory,
    fork_epoch: u64,
) -> Option<super::n2c_query::EraBound> {
    let last = era_history_summaries(eh).pop()?;
    if last.end.is_some() || last.epoch_size == 0 || fork_epoch <= last.start_epoch {
        return None;
    }
    Some(era_bound_at_epoch(&last, fork_epoch))
}

/// Bound the final era of an `EraHistory` reply by its safe zone, as `summarize` does.
///
/// ouroboros-consensus `HardFork/History/Summary.hs` `summarize`, the case with no known
/// transition (`AtMostNil`): for a `StandardSafeZone safeFromTip` the era ends, exclusive,
/// at the first epoch boundary at or after `max (next ledgerTip) (start slot) +
/// safeFromTip`, where `next Origin = 0` and `next (NotOrigin s) = s + 1`
/// (`slotToEpochBound`, then `mkUpperBound`: whole epochs from the start, the slots and
/// the time follow). Only an era with `UnsafeIndefiniteSafeZone` is `EraUnbounded`, and the
/// era list cardano-node runs does not end with one: its final era, Conway, is followed by
/// Dijkstra, so Conway's summary is bounded. A reply that leaves the final era unbounded
/// differs from cardano-node's in that era's end, its safe zone and every `cborHex`
/// cardano-cli derives from it.
pub(crate) fn with_final_era_horizon(
    mut summaries: Vec<super::n2c_query::EraSummary>,
    tip_slot: Option<u64>,
) -> Vec<super::n2c_query::EraSummary> {
    let Some(last) = summaries.last_mut() else {
        return summaries;
    };
    if last.end.is_some() || last.epoch_size == 0 {
        return summaries;
    }
    let next_tip = tip_slot.map_or(0, |s| s + 1);
    let hi_slot = next_tip.max(last.start_slot).saturating_add(last.safe_zone);
    let slots = hi_slot - last.start_slot;
    let epochs = slots / last.epoch_size + u64::from(slots % last.epoch_size != 0);
    last.end = Some(era_bound_at_epoch(last, last.start_epoch + epochs));
    summaries
}

// ─── Private helpers ──────────────────────────────────────────────────────────

/// The end of the CURRENT era when its transition is KNOWN, from the era history itself.
///
/// Read from the raw exports, NOT from [`build_era_summaries_with`]: the `GetInterpreter`
/// summaries give the final era a safe-zone horizon as its end (`with_final_era_horizon`),
/// which is not a transition. `GetEraStart` for the next era answers `Nothing` unless a
/// transition is known (consensus `SituatedNext`).
pub(crate) fn known_era_transition(
    eh: &dugite_consensus::era_history::EraHistory,
) -> Option<super::n2c_query::EraBound> {
    era_history_summaries(eh).pop().and_then(|e| e.end)
}

/// Return the canonical action-type string for a `GovAction`.
pub(crate) fn gov_action_type_str(
    action: &dugite_primitives::transaction::GovAction,
) -> &'static str {
    use dugite_primitives::transaction::GovAction;
    match action {
        GovAction::ParameterChange { .. } => "ParameterChange",
        GovAction::HardForkInitiation { .. } => "HardForkInitiation",
        GovAction::TreasuryWithdrawals { .. } => "TreasuryWithdrawals",
        GovAction::NoConfidence { .. } => "NoConfidence",
        GovAction::UpdateCommittee { .. } => "UpdateCommittee",
        GovAction::NewConstitution { .. } => "NewConstitution",
        GovAction::InfoAction => "InfoAction",
    }
}

/// Build a canonically-ordered, decode-safe list of `ProposalSnapshot`s from
/// a proposals map, its companion votes map, and the four enacted-purpose
/// roots active at that map's snapshot time.
///
/// Shared by both proposal views so their sort/pruning logic can never drift
/// apart:
///   * the LIVE view (`GetGovState`'s `ConwayGovState.cgsProposals`), fed
///     `ls.gov.governance.{proposals,votes_by_action,enacted_*}`.
///   * the FROZEN DRep-pulser view (`GetProposals`, tag 31, #922), fed the
///     equivalent fields off `PulsingSnapshot`.
///
/// Haskell `mkProposals` rebuilds the proposal forest by folding over the
/// OMap in insertion order: every child's `prev_action_id` must already be
/// either an enacted root or an ancestor present in the iteration so far.
/// Dugite stores proposals in a map keyed by `GovActionId` (hash order), so
/// this function re-derives submission order via `submission_index` (#799,
/// #906) and re-applies the same admission check Haskell's fold performs,
/// dropping any proposal whose `prev_action_id` doesn't resolve — this keeps
/// the wire response decodable when historical state outlives a root-update
/// event (see the inline comment on the `retain` call below).
#[allow(clippy::too_many_arguments)]
fn build_proposal_snapshot_list(
    proposals: &imbl::OrdMap<
        dugite_primitives::transaction::GovActionId,
        dugite_ledger::state::ProposalState,
    >,
    votes_by_action: &imbl::OrdMap<
        dugite_primitives::transaction::GovActionId,
        imbl::OrdMap<
            dugite_primitives::transaction::Voter,
            dugite_primitives::transaction::VotingProcedure,
        >,
    >,
    enacted_pparam_update: Option<&dugite_primitives::transaction::GovActionId>,
    enacted_hard_fork: Option<&dugite_primitives::transaction::GovActionId>,
    enacted_committee: Option<&dugite_primitives::transaction::GovActionId>,
    enacted_constitution: Option<&dugite_primitives::transaction::GovActionId>,
) -> Vec<super::n2c_query::ProposalSnapshot> {
    use dugite_primitives::transaction::GovAction;

    // Haskell returns proposals in on-chain SUBMISSION order, not sorted by
    // GovActionId. `queryProposals` reads the pulser's `dpProposals` /
    // snapshot's `psProposals`, both of which come from
    // `proposalsActions = OMap.toStrictSeq pProps`, and `pProps` is appended
    // to (`OMap.||>`) by the GOV rule as each proposal is processed.
    //
    // dugite's `proposals` is an ImblOrdMap keyed by GovActionId, so its
    // natural iteration order is by hash. `submission_index` (#799) is the
    // monotonic counter that recovers submission order — the same field the
    // ratification tie-break already relies on. Sorting by (proposed_epoch,
    // txId) instead put the sequence in hash order within an epoch, which is
    // what made `proposals` and the proposals array inside `gov-state`
    // diverge from cardano-node (#906).
    let mut sorted_proposals: Vec<(
        &dugite_primitives::transaction::GovActionId,
        &dugite_ledger::state::ProposalState,
    )> = proposals.iter().collect();
    sorted_proposals.sort_by(|(a_id, a), (b_id, b)| {
        a.submission_index
            .cmp(&b.submission_index)
            .then_with(|| {
                a_id.transaction_id
                    .as_ref()
                    .cmp(b_id.transaction_id.as_ref())
            })
            .then_with(|| a_id.action_index.cmp(&b_id.action_index))
    });

    // Haskell's `mkProposals` invokes `proposalsAddAction` for every
    // GovActionState in the decoded OMap, and the fold bails the moment a
    // proposal's `prev_action_id` does not resolve to either:
    //   * the current enacted root for that purpose, or
    //   * an ancestor already inserted in this fold.
    //
    // Dugite's `apply_block` path inserts proposals into the map but does not
    // always prune stale siblings when a sibling of the same purpose enacts —
    // historical state from earlier epochs can outlive the root-update
    // event, leaving proposals whose `prev_action_id` points at a
    // now-superseded root. Sending those raw to cardano-cli surfaces as
    // `mkProposals: Could not add a proposal …` and aborts the entire decode.
    //
    // To keep the query response decodable we replay the same admission
    // check here and silently drop unresolvable proposals. This makes the
    // wire response self-consistent for `cardano-cli` while the underlying
    // source-of-truth bug (the sibling-cleanup gap on enactment) is tracked
    // separately.
    let enacted_roots: std::collections::HashSet<&dugite_primitives::transaction::GovActionId> = [
        enacted_pparam_update,
        enacted_hard_fork,
        enacted_committee,
        enacted_constitution,
    ]
    .into_iter()
    .flatten()
    .collect();
    let extract_prev = |a: &GovAction| -> Option<dugite_primitives::transaction::GovActionId> {
        match a {
            GovAction::ParameterChange { prev_action_id, .. }
            | GovAction::HardForkInitiation { prev_action_id, .. }
            | GovAction::NoConfidence { prev_action_id, .. }
            | GovAction::UpdateCommittee { prev_action_id, .. }
            | GovAction::NewConstitution { prev_action_id, .. } => prev_action_id.clone(),
            GovAction::TreasuryWithdrawals { .. } | GovAction::InfoAction => None,
        }
    };
    let mut admitted_ids: std::collections::HashSet<dugite_primitives::transaction::GovActionId> =
        std::collections::HashSet::new();
    sorted_proposals.retain(|(action_id, state)| {
        let prev = extract_prev(&state.procedure.gov_action);
        let ok = match prev {
            None => true, // Treasury/Info/root proposals always admitted.
            Some(ref p) => admitted_ids.contains(p) || enacted_roots.contains(p),
        };
        if ok {
            admitted_ids.insert((*action_id).clone());
        } else {
            tracing::debug!(
                action_id = %action_id.transaction_id.to_hex(),
                idx = action_id.action_index,
                prev = %prev.map(|p| p.transaction_id.to_hex()).unwrap_or_default(),
                "gov-state: dropping proposal with unresolved prev_action_id (stale sibling after root enactment)"
            );
        }
        ok
    });

    sorted_proposals
        .into_iter()
        .map(|(action_id, state)| proposal_snapshot(action_id, state, votes_by_action))
        .collect()
}

/// One `GovActionState`, with its votes taken from `votes_by_action`.
fn proposal_snapshot(
    action_id: &dugite_primitives::transaction::GovActionId,
    state: &dugite_ledger::state::ProposalState,
    votes_by_action: &imbl::OrdMap<
        dugite_primitives::transaction::GovActionId,
        imbl::OrdMap<
            dugite_primitives::transaction::Voter,
            dugite_primitives::transaction::VotingProcedure,
        >,
    >,
) -> super::n2c_query::ProposalSnapshot {
    let (committee_votes, drep_votes, spo_votes) = build_vote_maps(votes_by_action, action_id);
    super::n2c_query::ProposalSnapshot {
        tx_id: action_id.transaction_id.as_ref().to_vec(),
        action_index: action_id.action_index,
        action_type: gov_action_type_str(&state.procedure.gov_action).to_string(),
        proposed_epoch: state.proposed_epoch.0,
        expires_epoch: state.expires_epoch.0,
        yes_votes: state.yes_votes,
        no_votes: state.no_votes,
        abstain_votes: state.abstain_votes,
        deposit: state.procedure.deposit.0,
        return_addr: state.procedure.return_addr.clone(),
        anchor_url: state.procedure.anchor.url.clone(),
        anchor_hash: state.procedure.anchor.data_hash.as_ref().to_vec(),
        gov_action: state.procedure.gov_action.clone(),
        committee_votes,
        drep_votes,
        spo_votes,
    }
}

/// Build per-credential committee/DRep/SPO vote vectors for a governance action.
///
/// `votes_by_action` is passed explicitly (rather than a `&LedgerState`) so
/// this can be sourced from either the LIVE `governance.votes_by_action` or a
/// FROZEN [`dugite_ledger::state::PulsingSnapshot::votes_by_action`] —
/// mirroring `count_votes_by_type`'s existing live/frozen duality and letting
/// `GetProposals` (#922) answer with the votes AS THEY WERE at the pulser
/// snapshot, not live votes cast after it.
#[allow(clippy::type_complexity)]
pub(crate) fn build_vote_maps(
    votes_by_action: &imbl::OrdMap<
        dugite_primitives::transaction::GovActionId,
        imbl::OrdMap<
            dugite_primitives::transaction::Voter,
            dugite_primitives::transaction::VotingProcedure,
        >,
    >,
    action_id: &dugite_primitives::transaction::GovActionId,
) -> (
    Vec<(Vec<u8>, u8, u8)>,
    Vec<(Vec<u8>, u8, u8)>,
    Vec<(Vec<u8>, u8)>,
) {
    use dugite_primitives::transaction::Voter;
    use std::collections::BTreeMap;
    // Haskell semantics: `proposalsAddVote` calls `Map.insert k vote`,
    // i.e. the latest vote from a given voter overwrites any prior vote
    // on the same governance action. Dugite stores votes as
    // `ImblOrdMap<Voter, VotingProcedure>` in `votes_by_action` (already
    // last-vote-wins per voter), so no duplicate voter can reach this point;
    // we still re-collect into per-credential `BTreeMap`s below to split by
    // voter role and produce a canonically-sorted, duplicate-free wire map.
    //
    // (A duplicate key on the wire would make Haskell's
    // `decodeMapEnforceNoDuplicates` fail with "Final number of elements:
    // <unique> does not match the total count that was decoded: <raw>",
    // rejecting the whole gov-state response as "Active proposals: 0".)
    let mut committee_map: BTreeMap<(Vec<u8>, u8), u8> = BTreeMap::new();
    let mut drep_map: BTreeMap<(Vec<u8>, u8), u8> = BTreeMap::new();
    let mut spo_map: BTreeMap<Vec<u8>, u8> = BTreeMap::new();
    if let Some(votes) = votes_by_action.get(action_id) {
        for (voter, procedure) in votes {
            let vote_u8 = match procedure.vote {
                dugite_primitives::transaction::Vote::No => 0u8,
                dugite_primitives::transaction::Vote::Yes => 1u8,
                dugite_primitives::transaction::Vote::Abstain => 2u8,
            };
            match voter {
                Voter::ConstitutionalCommittee(cred) => {
                    let (cred_type, hash) = credential_to_bytes(cred);
                    committee_map.insert((hash, cred_type), vote_u8);
                }
                Voter::DRep(cred) => {
                    let (cred_type, hash) = credential_to_bytes(cred);
                    drep_map.insert((hash, cred_type), vote_u8);
                }
                Voter::StakePool(pool_hash) => {
                    spo_map.insert(pool_hash.as_ref()[..28].to_vec(), vote_u8);
                }
            }
        }
    }
    let committee_votes = committee_map
        .into_iter()
        .map(|((hash, ct), v)| (hash, ct, v))
        .collect();
    let drep_votes = drep_map
        .into_iter()
        .map(|((hash, ct), v)| (hash, ct, v))
        .collect();
    let spo_votes = spo_map.into_iter().collect();
    (committee_votes, drep_votes, spo_votes)
}

/// Build a `ProtocolParamsSnapshot` from ledger protocol parameters.
///
/// Shared by the current-params snapshot and the previous-params snapshot
/// (`previousPParams` in `query gov-state`), which must be the parameters in
/// force BEFORE the most recent epoch-boundary enactment. Those used to be
/// filled in with the current params under a "best available" comment, so a
/// ParameterChange made gov-state's previousPParams wrong until the next
/// change happened to make it right again.
fn protocol_params_snapshot(
    pp: &dugite_primitives::protocol_params::ProtocolParameters,
) -> super::n2c_query::ProtocolParamsSnapshot {
    super::n2c_query::ProtocolParamsSnapshot {
        min_fee_a: pp.min_fee_a,
        min_fee_b: pp.min_fee_b,
        max_block_body_size: pp.max_block_body_size,
        max_tx_size: pp.max_tx_size,
        max_block_header_size: pp.max_block_header_size,
        key_deposit: pp.key_deposit.0,
        pool_deposit: pp.pool_deposit.0,
        e_max: pp.e_max,
        n_opt: pp.n_opt,
        a0_num: pp.a0.numerator,
        a0_den: pp.a0.denominator,
        rho_num: pp.rho.numerator,
        rho_den: pp.rho.denominator,
        tau_num: pp.tau.numerator,
        tau_den: pp.tau.denominator,
        min_pool_cost: pp.min_pool_cost.0,
        ada_per_utxo_byte: pp.ada_per_utxo_byte.0,
        cost_models_v1: pp.cost_models.plutus_v1.clone(),
        cost_models_v2: pp.cost_models.plutus_v2.clone(),
        cost_models_v3: pp.cost_models.plutus_v3.clone(),
        cost_models_v4: pp.cost_models.plutus_v4.clone(),
        cost_models_unknown: pp.cost_models.unknown_cost_models.clone(),
        execution_costs_mem_num: pp.execution_costs.mem_price.numerator,
        execution_costs_mem_den: pp.execution_costs.mem_price.denominator,
        execution_costs_step_num: pp.execution_costs.step_price.numerator,
        execution_costs_step_den: pp.execution_costs.step_price.denominator,
        max_tx_ex_mem: pp.max_tx_ex_units.mem,
        max_tx_ex_steps: pp.max_tx_ex_units.steps,
        max_block_ex_mem: pp.max_block_ex_units.mem,
        max_block_ex_steps: pp.max_block_ex_units.steps,
        max_val_size: pp.max_val_size,
        collateral_percentage: pp.collateral_percentage,
        max_collateral_inputs: pp.max_collateral_inputs,
        protocol_version_major: pp.protocol_version_major,
        protocol_version_minor: pp.protocol_version_minor,
        min_fee_ref_script_cost_per_byte_num: pp.min_fee_ref_script_cost_per_byte.numerator,
        min_fee_ref_script_cost_per_byte_den: pp.min_fee_ref_script_cost_per_byte.denominator,
        drep_deposit: pp.drep_deposit.0,
        drep_activity: pp.drep_activity,
        gov_action_deposit: pp.gov_action_deposit.0,
        gov_action_lifetime: pp.gov_action_lifetime,
        committee_min_size: pp.committee_min_size,
        committee_max_term_length: pp.committee_max_term_length,
        dvt_pp_network_group_num: pp.dvt_pp_network_group.numerator,
        dvt_pp_network_group_den: pp.dvt_pp_network_group.denominator,
        dvt_pp_economic_group_num: pp.dvt_pp_economic_group.numerator,
        dvt_pp_economic_group_den: pp.dvt_pp_economic_group.denominator,
        dvt_pp_technical_group_num: pp.dvt_pp_technical_group.numerator,
        dvt_pp_technical_group_den: pp.dvt_pp_technical_group.denominator,
        dvt_pp_gov_group_num: pp.dvt_pp_gov_group.numerator,
        dvt_pp_gov_group_den: pp.dvt_pp_gov_group.denominator,
        dvt_hard_fork_num: pp.dvt_hard_fork.numerator,
        dvt_hard_fork_den: pp.dvt_hard_fork.denominator,
        dvt_no_confidence_num: pp.dvt_no_confidence.numerator,
        dvt_no_confidence_den: pp.dvt_no_confidence.denominator,
        dvt_committee_normal_num: pp.dvt_committee_normal.numerator,
        dvt_committee_normal_den: pp.dvt_committee_normal.denominator,
        dvt_committee_no_confidence_num: pp.dvt_committee_no_confidence.numerator,
        dvt_committee_no_confidence_den: pp.dvt_committee_no_confidence.denominator,
        dvt_constitution_num: pp.dvt_constitution.numerator,
        dvt_constitution_den: pp.dvt_constitution.denominator,
        dvt_treasury_withdrawal_num: pp.dvt_treasury_withdrawal.numerator,
        dvt_treasury_withdrawal_den: pp.dvt_treasury_withdrawal.denominator,
        pvt_motion_no_confidence_num: pp.pvt_motion_no_confidence.numerator,
        pvt_motion_no_confidence_den: pp.pvt_motion_no_confidence.denominator,
        pvt_committee_normal_num: pp.pvt_committee_normal.numerator,
        pvt_committee_normal_den: pp.pvt_committee_normal.denominator,
        pvt_committee_no_confidence_num: pp.pvt_committee_no_confidence.numerator,
        pvt_committee_no_confidence_den: pp.pvt_committee_no_confidence.denominator,
        pvt_hard_fork_num: pp.pvt_hard_fork.numerator,
        pvt_hard_fork_den: pp.pvt_hard_fork.denominator,
        pvt_pp_security_group_num: pp.pvt_pp_security_group.numerator,
        pvt_pp_security_group_den: pp.pvt_pp_security_group.denominator,
        dijkstra: pp.dijkstra.clone(),
        d_num: pp.d.numerator,
        d_den: pp.d.denominator,
        // `ppExtraEntropy` is not kept in `ProtocolParameters`; the current params'
        // snapshot fills it from the consensus state (`update_query_state`).
        extra_entropy: None,
        min_utxo_value: pp.min_utxo_value.0,
        coins_per_utxo_word: pp.coins_per_utxo_word.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `PParams` of cardano-node 12.0.1 around preview's fork, and what this node answers for
    /// them: before the fork the 31 fields of Conway, after it all 54. The query's bytes are the
    /// ledger state's (the 1525 file is also cardano-node's reply to `GetCurrentPParams`).
    #[test]
    fn the_fork_parameters_are_answered_with_cardano_nodes_bytes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dugite-serialization/tests/fixtures/preview_dijkstra_fork");
        let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
        let read = |name: &str| std::fs::read(dir.join(format!("{name}-pparams.cbor"))).unwrap();
        for (before, after) in [
            ("epoch1524-cur", "epoch1525-prev"),
            ("epoch1524-future", "epoch1525-cur"),
        ] {
            let (mut params, _) =
                dugite_serialization::haskell_snapshot::pparams::decode_pparams(&read(before))
                    .unwrap();
            let answer = |params: &dugite_primitives::protocol_params::ProtocolParameters| {
                let mut buf = Vec::new();
                super::super::n2c_query::encoding::encode_protocol_params_cbor(
                    &mut minicbor::Encoder::new(&mut buf),
                    &protocol_params_snapshot(params),
                );
                hex::encode(buf)
            };
            assert_eq!(answer(&params), hex::encode(read(before)), "{before}");
            genesis.upgrade(&mut params);
            assert_eq!(answer(&params), hex::encode(read(after)), "{after}");
        }
    }
    use dugite_ledger::state::DRepRegistration;
    use dugite_ledger::LedgerState;
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::transaction::{
        Anchor, Constitution, GovAction, GovActionId, Rational, Vote, Voter, VotingProcedure,
    };
    use dugite_primitives::{EpochNo, Lovelace};
    use std::sync::Arc;

    // ─── GetCommitteeState: hot credential type ────────────────────────────────
    //
    // cardano-ledger `Api/State/Query/CommitteeMembersState.hs` (the revision
    // cardano-node 11.2.x pins): `HotCredAuthStatus` encodes
    // `MemberAuthorized cred -> [0, cred]`, where `cred` is the ledger `Credential`
    // (`KeyHashObj h -> [0, h]`, `ScriptHashObj h -> [1, h]`). A script hot
    // credential therefore has to come out as `[0, [1, h28]]`.

    /// Apply `certs` to `ls` through the live Conway tx handler.
    fn apply_committee_certs(
        ls: &mut LedgerState,
        certs: Vec<dugite_primitives::transaction::Certificate>,
    ) {
        use dugite_ledger::eras::conway::ConwayRules;
        use dugite_ledger::eras::{EraRules, RuleContext};
        use dugite_ledger::state::BlockValidationMode;
        use dugite_primitives::era::Era;
        use dugite_primitives::transaction::{Transaction, TransactionBody, TransactionWitnessSet};

        let params = ls.epochs.protocol_params.clone();
        let delegates = std::collections::HashMap::new();
        let ctx = RuleContext {
            params: &params,
            current_slot: 100,
            current_epoch: EpochNo(5),
            era: Era::Conway,
            slot_config: None,
            node_network: None,
            genesis_delegates: &delegates,
            update_quorum: 5,
            epoch_length: 432000,
            shelley_transition_epoch: 0,
            byron_epoch_length: 21600,
            stability_window: 129600,
            stability_window_3kf: 129600,
            randomness_stabilisation_window: 129600,
            tx_index: 0,
            conway_genesis: None,
            dijkstra_genesis: None,
            max_lovelace_supply: 45_000_000_000_000_000,
            leios_max_key_age: 0,
        };
        let rules = ConwayRules::new();
        for (i, cert) in certs.into_iter().enumerate() {
            let tx = Transaction {
                era: Era::Conway,
                hash: Hash32::from_bytes([0x20 + i as u8; 32]),
                body: TransactionBody {
                    certificates: vec![cert],
                    ..TransactionBody::default()
                },
                witness_set: TransactionWitnessSet::default(),
                is_valid: true,
                auxiliary_data: None,
                raw_cbor: Some(vec![0u8; 200]),
                raw_body_cbor: None,
                raw_witness_cbor: None,
            };
            rules
                .apply_valid_tx(
                    &tx,
                    BlockValidationMode::ApplyOnly,
                    &ctx,
                    &mut ls.utxo,
                    &mut ls.certs,
                    &mut ls.gov,
                    &mut ls.epochs,
                )
                .expect("committee certificate applies");
        }
    }

    /// Encode a one-member `GetCommitteeState` reply for `ls` and return
    /// `(hot_status_tag, hot_credential_type, hot_hash)` as a decoder reads them.
    fn wire_hot_credential(ls: &LedgerState) -> (u32, Option<(u8, Vec<u8>)>) {
        use crate::node::n2c_query::encoding::{
            committee_after_enacted, encode_query_result, strip_wrappers_for_test,
        };
        use crate::node::n2c_query::QueryResult;

        let snapshot = build_committee_snapshot(ls);
        let next = committee_after_enacted(&snapshot, &[]);
        let encoded = encode_query_result(&QueryResult::CommitteeState(
            snapshot,
            next,
            Default::default(),
        ));
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        dec.array().unwrap(); // CommitteeMembersState array(3)
        assert_eq!(dec.map().unwrap(), Some(1));
        dec.array().unwrap(); // cold credential
        dec.u8().unwrap();
        dec.bytes().unwrap();
        dec.array().unwrap(); // CommitteeMemberState array(4)
        let len = dec.array().unwrap().unwrap(); // HotCredAuthStatus
        let tag = dec.u32().unwrap();
        if tag == 0 {
            assert_eq!(len, 2);
            dec.array().unwrap();
            let ty = dec.u8().unwrap();
            let hash = dec.bytes().unwrap().to_vec();
            (tag, Some((ty, hash)))
        } else {
            (tag, None)
        }
    }

    /// `GetSPOStakeDistr` answers from the frozen pulser (`psPoolDistr`), so the
    /// proposal deposits are in it and live delegation is not.
    #[test]
    fn spo_stake_distr_reports_the_frozen_voting_stake() {
        use crate::node::n2c_query::{
            stake::handle_spo_stake_distr, NodeStateSnapshot, QueryResult,
        };
        let reply = |ls: &LedgerState| {
            let state = NodeStateSnapshot {
                spo_voting_stake: super::build_spo_voting_stake(ls),
                ..Default::default()
            };
            // `[]`: no filter.
            match handle_spo_stake_distr(&state, &mut minicbor::Decoder::new(&[0x80])) {
                QueryResult::SPOStakeDistr(entries) => entries,
                other => panic!("unexpected reply {other:?}"),
            }
        };
        let ls = dugite_ledger::state::test_fixtures::populated_ledger_state();
        assert_eq!(
            reply(&ls),
            vec![(vec![0x43; 28], 3_000_000u64), (vec![0x44; 28], 4_000_000)]
        );
        // `finishedPulserState` of `DRComplete def def` is empty.
        assert_eq!(
            reply(&LedgerState::new(ProtocolParameters::mainnet_defaults())),
            vec![]
        );
    }

    /// A delegation that waits for its slot is in the answer, each part in its place.
    #[test]
    fn the_ledger_state_detail_has_the_future_genesis_delegations() {
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let [genesis, delegate] = [1, 2].map(|byte| Hash28::from_bytes([byte; 28]));
        let vrf = Hash32::from_bytes([3; 32]);
        ls.future_gen_delegs.insert((777, genesis), (delegate, vrf));
        assert_eq!(
            super::build_ledger_state_detail(&ls).future_gen_delegs,
            [crate::node::n2c_query::FutureGenDelegSnapshot {
                slot: 777,
                genesis_key_hash: [1; 28],
                delegate_key_hash: [2; 28],
                vrf_key_hash: [3; 32],
            }]
        );
    }

    /// `dsIRewards` in the answer: the credentials with their kinds, and each delta as what
    /// that pot gains.
    #[test]
    fn the_ledger_state_detail_has_the_pending_mir() {
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let key = Credential::VerificationKey(Hash28::from_bytes([1; 28]));
        let script = Credential::Script(Hash28::from_bytes([2; 28]));
        ls.certs.pending_mir_reserves = [(key.to_typed_hash32(), 5)].into();
        ls.certs.pending_mir_treasury = [(script.to_typed_hash32(), 7)].into();
        ls.certs.pending_mir_delta_reserves = 30;
        ls.certs.pending_mir_delta_treasury = 10;
        let pending = super::build_ledger_state_detail(&ls).instantaneous_rewards;
        assert_eq!(pending.reserves, [(0, [1; 28], 5)]);
        assert_eq!(pending.treasury, [(1, [2; 28], 7)]);
        assert_eq!((pending.delta_reserves, pending.delta_treasury), (-20, 20));
    }

    fn committee_ledger_with_member(cold: &Credential) -> LedgerState {
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epoch = EpochNo(5);
        Arc::make_mut(&mut ls.gov.governance)
            .committee_expiration
            .insert(cold.to_typed_hash32(), EpochNo(500));
        ls
    }

    /// After `NoConfidence` there is no committee (`ensCommitteeL .~ SNothing`,
    /// `Conway/Rules/Enact.hs` L104-106), so `GetCommitteeMembersState` has no
    /// threshold: an empty map, an empty Maybe and the epoch.
    #[test]
    fn committee_state_has_no_threshold_without_a_committee() {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        use crate::node::n2c_query::QueryResult;

        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epoch = EpochNo(5);
        // What enacting `NoConfidence` leaves (`enact_gov_action_impl`).
        let gov = Arc::make_mut(&mut ls.gov.governance);
        gov.committee_threshold = None;
        gov.no_confidence = true;

        let encoded = encode_query_result(&QueryResult::CommitteeState(
            build_committee_snapshot(&ls),
            None,
            Default::default(),
        ));
        assert_eq!(hex::encode(strip_wrappers_for_test(&encoded)), "83a08005");

        // `GetGovState`: its committee, element [1] of `ConwayGovState`, is
        // `SNothing` too.
        let gov = crate::node::n2c_query::types::GovStateSnapshot {
            committee: build_committee_snapshot(&ls),
            ..Default::default()
        };
        let encoded = encode_query_result(&QueryResult::GovState(Box::new(gov)));
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(7));
        dec.skip().unwrap(); // proposals
        let start = dec.position();
        dec.skip().unwrap();
        assert_eq!(hex::encode(&inner[start..dec.position()]), "80");
    }

    /// A script hot credential must reach the wire as `[0, [1, h28]]`, not as a
    /// key hash. Drives the live cert handler, then the snapshot builder and the
    /// real encoder.
    #[test]
    fn committee_state_reports_a_script_hot_credential_as_a_script() {
        use dugite_primitives::transaction::Certificate;
        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let hot = Credential::Script(Hash28::from_bytes([0xBB; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeHotAuth {
                cold_credential: cold,
                hot_credential: hot,
            }],
        );
        assert_eq!(
            wire_hot_credential(&ls),
            (0, Some((1, vec![0xBB; 28]))),
            "a script hot credential must be reported with credential type 1"
        );
    }

    /// cardano-ledger's own golden for `CommitteeMembersState`
    /// (`libs/cardano-ledger-api/golden/conway/cbor/queryCommitteeMembersState.cbor`
    /// at rev 95b369053fd32422695a81fb7d5289d6dd35eee2, byte for byte; it is
    /// `[CommitteeMembersState, CommitteeMembersState]` and the second holds a
    /// key-hash cold member with a SCRIPT hot credential, expiration 250, epoch 150).
    /// Its decoded JSON sits beside it in `golden/conway/json/`.
    const HASKELL_COMMITTEE_MEMBERS_STATE_GOLDEN: &str = concat!(
        "8283a0800083a58201581cb16b56f5ec064be6ac3cab6035efae86b366cc3dc4",
        "a0d571603d70e584820281827368747470733a2f2f6578616d706c652e636f6d",
        "582003170a2e7597b7b7e3d84c05391d139a62b157e78786d8c082f29dcf4c11",
        "1314028081008200581c58e1b65718531b42494610c506cef10ff031fa817a8f",
        "f75c0ab180e78482008201581c4bb4efce5b9566c44aafce0437573d28d6b226",
        "cbb15cf8ff3601293c008118fa81038200581c65fc709a5e019b8aba76f6977c",
        "1c8770e4b36fa76f434efc588747b784820280008119012c820419015e820058",
        "1ca646474b8f5431261506b6c273d307c7569a4eb6c96b42dd4a29520a848101",
        "0181186481018200581ce0a714319812c3f773ba04ec5d6b3ffcd5aad8500680",
        "5b047b0825418482008200581c92bf8969a49623af689a49861adf7639b25fd6",
        "63c95733f147f44e71008118c8810281d81e8202031896",
    );

    /// The bytes dugite emits for a member with a script hot credential must equal
    /// Haskell's golden bytes for the same member: the cold credential key, the
    /// `HotCredAuthStatus` (`[0, [1, h28]]`), the `MemberStatus` and the expiration.
    /// `NextEpochChange` (4th field) is compared separately: the golden's value
    /// (`ToBeExpired`) comes from a committee/epoch pairing this ledger fixture does
    /// not reproduce.
    #[test]
    fn committee_state_script_hot_credential_matches_the_haskell_golden() {
        use crate::node::n2c_query::encoding::{
            committee_after_enacted, encode_query_result, strip_wrappers_for_test,
        };
        use crate::node::n2c_query::QueryResult;
        use dugite_primitives::transaction::Certificate;

        // Raw bytes of: cold-credential key + the first three member-state fields.
        fn member_prefix(cbor: &[u8], cold_hash_prefix: &[u8]) -> Vec<u8> {
            let mut dec = minicbor::Decoder::new(cbor);
            let n = dec.map().unwrap().unwrap();
            for _ in 0..n {
                let key_start = dec.position();
                dec.skip().unwrap();
                let key_end = dec.position();
                let key = &cbor[key_start..key_end];
                dec.array().unwrap(); // CommitteeMemberState array(4)
                let val_start = dec.position();
                for _ in 0..3 {
                    dec.skip().unwrap();
                }
                let val_end = dec.position();
                dec.skip().unwrap(); // NextEpochChange
                if key
                    .windows(cold_hash_prefix.len())
                    .any(|w| w == cold_hash_prefix)
                {
                    let mut out = key.to_vec();
                    out.extend_from_slice(&cbor[val_start..val_end]);
                    return out;
                }
            }
            panic!("member not found");
        }

        let golden: Vec<u8> = {
            let h = HASKELL_COMMITTEE_MEMBERS_STATE_GOLDEN;
            (0..h.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
                .collect()
        };
        let mut gd = minicbor::Decoder::new(&golden);
        assert_eq!(gd.array().unwrap(), Some(2));
        gd.skip().unwrap(); // first (empty) state
        let golden_state = &golden[gd.position()..];
        let mut inner = minicbor::Decoder::new(golden_state);
        inner.array().unwrap();
        let golden_map = &golden_state[inner.position()..];
        let want = member_prefix(golden_map, &[0x58, 0xe1, 0xb6, 0x57]);

        let unhex = |h: &str| -> [u8; 28] {
            let mut b = [0u8; 28];
            for (i, byte) in b.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
            }
            b
        };
        let cold = Credential::VerificationKey(Hash28::from_bytes(unhex(
            "58e1b65718531b42494610c506cef10ff031fa817a8ff75c0ab180e7",
        )));
        let hot = Credential::Script(Hash28::from_bytes(unhex(
            "4bb4efce5b9566c44aafce0437573d28d6b226cbb15cf8ff3601293c",
        )));
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epoch = EpochNo(150);
        Arc::make_mut(&mut ls.gov.governance)
            .committee_expiration
            .insert(cold.to_typed_hash32(), EpochNo(250));
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeHotAuth {
                cold_credential: cold,
                hot_credential: hot,
            }],
        );
        let snapshot = build_committee_snapshot(&ls);
        let next = committee_after_enacted(&snapshot, &[]);
        let encoded = encode_query_result(&QueryResult::CommitteeState(
            snapshot,
            next,
            Default::default(),
        ));
        let ours = strip_wrappers_for_test(&encoded);
        let mut od = minicbor::Decoder::new(&ours);
        od.array().unwrap();
        let our_map = &ours[od.position()..];
        let got = member_prefix(our_map, &[0x58, 0xe1, 0xb6, 0x57]);

        assert_eq!(
            got, want,
            "dugite's member bytes must equal Haskell's golden bytes"
        );
    }

    /// The key-hash case is unchanged.
    #[test]
    fn committee_state_reports_a_key_hot_credential_as_a_key() {
        use dugite_primitives::transaction::Certificate;
        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let hot = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeHotAuth {
                cold_credential: cold,
                hot_credential: hot,
            }],
        );
        assert_eq!(wire_hot_credential(&ls), (0, Some((0, vec![0xBB; 28]))));
    }

    /// A resigned member reports `MemberResigned` (tag 2), with no hot credential.
    #[test]
    fn committee_state_reports_a_resigned_member_as_resigned() {
        use dugite_primitives::transaction::Certificate;
        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let hot = Credential::Script(Hash28::from_bytes([0xBB; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![
                Certificate::CommitteeHotAuth {
                    cold_credential: cold.clone(),
                    hot_credential: hot,
                },
                Certificate::CommitteeColdResign {
                    cold_credential: cold,
                    anchor: None,
                },
            ],
        );
        assert_eq!(wire_hot_credential(&ls), (2, None));
    }

    // ─── GetCommitteeMembersState: credentials only the committee state knows ───
    //
    // `queryCommitteeMembersState` (cardano-ledger rev 95b369053fd3,
    // `Api/State/Query.hs` L315-347) takes `Set.unions [keysSet comMembers, keysSet
    // comStateMembers, keysSet nextComMembers]` when the status filter is empty or names
    // `Unrecognized`. GOVCERT (`Conway/Rules/GovCert.hs` L196-205) lets a credential that is only
    // a potential member of a pending `UpdateCommittee` authorise a hot key, so the committee
    // state can hold a credential the live committee does not.

    /// One decoded row of a `GetCommitteeMembersState` reply.
    #[derive(Debug, PartialEq)]
    struct MemberRow {
        cold: (u8, Vec<u8>),
        hot_status: u32,
        hot: Option<(u8, Vec<u8>)>,
        /// `MemberResigned`'s `Maybe Anchor` as `(url, data_hash)`.
        anchor: Option<(String, Vec<u8>)>,
        member_status: u8,
        expiry: Option<u64>,
        next_change: u32,
    }

    /// Answer `GetCommitteeMembersState` for `ls` through the real handler and the real encoder.
    /// `hot` and `statuses` are the request's filter sets; `next` is the post-ratification
    /// committee.
    fn committee_members_reply(
        ls: &LedgerState,
        hot: &[(u8, [u8; 28])],
        statuses: &[u8],
        next: crate::node::n2c_query::types::NextCommittee,
    ) -> Vec<MemberRow> {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        use crate::node::n2c_query::governance::handle_committee_state;
        use crate::node::n2c_query::{NodeStateSnapshot, QueryResult};

        // The request body after `[27`: three `Set`s, each `tag(258)` + definite array.
        let mut req = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut req);
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(0).unwrap(); // cold credentials
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(hot.len() as u64).unwrap();
        for (ty, h) in hot {
            enc.array(2).unwrap().u8(*ty).unwrap().bytes(h).unwrap();
        }
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(statuses.len() as u64).unwrap();
        for st in statuses {
            enc.u8(*st).unwrap();
        }

        let state = NodeStateSnapshot {
            committee: build_committee_snapshot(ls),
            ..NodeStateSnapshot::default()
        };
        let QueryResult::CommitteeState(committee, _, filter) =
            handle_committee_state(&state, &mut minicbor::Decoder::new(&req))
        else {
            panic!("expected CommitteeState");
        };
        let encoded = encode_query_result(&QueryResult::CommitteeState(committee, next, filter));
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(3));
        let mut rows = Vec::new();
        let n = dec
            .map()
            .unwrap()
            .expect("a map of 23 or fewer is definite");
        for _ in 0..n {
            assert_eq!(dec.array().unwrap(), Some(2));
            let cold = (dec.u8().unwrap(), dec.bytes().unwrap().to_vec());
            assert_eq!(dec.array().unwrap(), Some(4));
            let len = dec.array().unwrap().unwrap();
            let hot_status = dec.u32().unwrap();
            let mut anchor = None;
            let hot = if hot_status == 0 {
                assert_eq!(len, 2);
                dec.array().unwrap();
                Some((dec.u8().unwrap(), dec.bytes().unwrap().to_vec()))
            } else {
                if hot_status == 2 {
                    assert_eq!(len, 2, "MemberResigned is [2, Maybe Anchor]");
                    // `Maybe Anchor`: `[]` or `[[url, hash]]`.
                    anchor = match dec.array().unwrap() {
                        Some(0) => None,
                        Some(1) => {
                            assert_eq!(dec.array().unwrap(), Some(2), "Anchor");
                            Some((
                                dec.str().unwrap().to_string(),
                                dec.bytes().unwrap().to_vec(),
                            ))
                        }
                        other => panic!("Maybe Anchor: {other:?}"),
                    };
                }
                None
            };
            let member_status = dec.u8().unwrap();
            let expiry = match dec.array().unwrap() {
                Some(0) => None,
                Some(1) => Some(dec.u64().unwrap()),
                other => panic!("Maybe EpochNo: {other:?}"),
            };
            let nlen = dec.array().unwrap().unwrap();
            let next_change = dec.u32().unwrap();
            if next_change == 4 {
                assert_eq!(nlen, 2);
                dec.u64().unwrap();
            }
            rows.push(MemberRow {
                cold,
                hot_status,
                hot,
                anchor,
                member_status,
                expiry,
                next_change,
            });
        }
        rows
    }

    /// A cold credential that is NOT in the live committee but authorised a hot key (a potential
    /// member of a pending `UpdateCommittee`) is a row of the reply: `MemberAuthorized`,
    /// `Unrecognized`, no expiration, and `ToBeRemoved` (it is in no next committee). Before, the
    /// reply only had the live committee's rows.
    #[test]
    fn committee_members_state_reports_a_hot_key_authorised_non_member() {
        use dugite_primitives::transaction::Certificate;
        let member = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let outsider = Credential::VerificationKey(Hash28::from_bytes([0xD0; 28]));
        let hot = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
        let mut ls = committee_ledger_with_member(&member);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeHotAuth {
                cold_credential: outsider,
                hot_credential: hot,
            }],
        );
        let rows = committee_members_reply(&ls, &[], &[], Some(next_with(&[(0, [0xC0; 28], 500)])));
        assert_eq!(
            rows,
            vec![
                MemberRow {
                    cold: (0, vec![0xC0; 28]),
                    hot_status: 1,
                    hot: None,
                    anchor: None,
                    member_status: 0,
                    expiry: Some(500),
                    next_change: 2, // NoChangeExpected
                },
                MemberRow {
                    cold: (0, vec![0xD0; 28]),
                    hot_status: 0,
                    hot: Some((0, vec![0xBB; 28])),
                    anchor: None,
                    member_status: 2, // Unrecognized
                    expiry: None,
                    next_change: 1, // ToBeRemoved
                },
            ]
        );
    }

    /// The reported symptom: a hot-key filter naming the outsider's hot key returned no row.
    #[test]
    fn committee_members_state_hot_filter_finds_a_non_member() {
        use dugite_primitives::transaction::Certificate;
        let member = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let outsider = Credential::VerificationKey(Hash28::from_bytes([0xD0; 28]));
        let hot = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
        let mut ls = committee_ledger_with_member(&member);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeHotAuth {
                cold_credential: outsider,
                hot_credential: hot,
            }],
        );
        let next = Some(next_with(&[(0, [0xC0; 28], 500)]));
        let rows = committee_members_reply(&ls, &[(0, [0xBB; 28])], &[], next.clone());
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].cold, (0, vec![0xD0; 28]));

        // `Unrecognized` in the status filter keeps the union; any other status set narrows the
        // candidates to `comMembers` (L328-336), so the outsider drops out.
        let rows = committee_members_reply(&ls, &[(0, [0xBB; 28])], &[2], next.clone());
        assert_eq!(rows.len(), 1, "{rows:?}");
        let rows = committee_members_reply(&ls, &[], &[0, 1], next);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].cold, (0, vec![0xC0; 28]));
    }

    /// A resignation recorded for a non-member is a row too (`MemberResigned`), and one the
    /// post-ratification committee seats is `ToBeEnacted` (`not inCurrent && inNext`).
    #[test]
    fn committee_members_state_reports_a_resigned_non_member_and_to_be_enacted() {
        use dugite_primitives::transaction::Certificate;
        let member = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let outsider = Credential::VerificationKey(Hash28::from_bytes([0xD0; 28]));
        let mut ls = committee_ledger_with_member(&member);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeColdResign {
                cold_credential: outsider,
                anchor: None,
            }],
        );
        let rows = committee_members_reply(&ls, &[], &[], None);
        let outsider_row = rows.iter().find(|r| r.cold.1 == vec![0xD0; 28]).unwrap();
        assert_eq!(outsider_row.hot_status, 2);
        assert_eq!(outsider_row.member_status, 2);
        assert_eq!(outsider_row.expiry, None);
        assert_eq!(
            outsider_row.next_change, 1,
            "no next committee: ToBeRemoved"
        );

        let rows = committee_members_reply(
            &ls,
            &[],
            &[],
            Some(next_with(&[(0, [0xC0; 28], 500), (0, [0xD0; 28], 600)])),
        );
        assert_eq!(rows.len(), 2, "no row is listed twice: {rows:?}");
        let outsider_row = rows.iter().find(|r| r.cold.1 == vec![0xD0; 28]).unwrap();
        assert_eq!(outsider_row.next_change, 0, "ToBeEnacted");
    }

    // ─── GetCommitteeMembersState: a resignation's anchor ───────────────────────
    //
    // `queryCommitteeMembersState` (cardano-ledger rev 95b369053fd3, `Api/State/Query.hs`
    // L362-367) maps the committee-state entry through
    //
    //   Just (CommitteeMemberResigned anchor) -> MemberResigned (strictMaybeToMaybe anchor)
    //
    // and `HotCredAuthStatus` encodes `MemberResigned anchor -> Sum MemberResigned 2 !> To anchor`
    // (`Api/State/Query/Governance.hs` L57-62), so the reply carries the resignation's
    // `Maybe Anchor`: `[2, []]` or `[2, [[url, hash]]]`.

    fn resign_anchor() -> Anchor {
        Anchor {
            url: "https://example.com/resign.json".to_string(),
            data_hash: Hash32::from_bytes([0xAB; 32]),
        }
    }

    /// The raw bytes of the first member's `HotCredAuthStatus` in a `GetCommitteeMembersState`
    /// reply, through the real handler and encoder.
    fn raw_hot_cred_auth_status(ls: &LedgerState) -> Vec<u8> {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        use crate::node::n2c_query::governance::handle_committee_state;
        use crate::node::n2c_query::{NodeStateSnapshot, QueryResult};

        // Three empty `Set`s: no filter.
        let req = [
            0xd9, 0x01, 0x02, 0x80, 0xd9, 0x01, 0x02, 0x80, 0xd9, 0x01, 0x02, 0x80,
        ];
        let state = NodeStateSnapshot {
            committee: build_committee_snapshot(ls),
            ..NodeStateSnapshot::default()
        };
        let result = handle_committee_state(&state, &mut minicbor::Decoder::new(&req));
        let QueryResult::CommitteeState(committee, _, filter) = result else {
            panic!("expected CommitteeState");
        };
        let encoded = encode_query_result(&QueryResult::CommitteeState(committee, None, filter));
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        dec.array().unwrap(); // CommitteeMembersState
        dec.map().unwrap();
        dec.skip().unwrap(); // cold credential
        dec.array().unwrap(); // CommitteeMemberState
        let start = dec.position();
        dec.skip().unwrap();
        inner[start..dec.position()].to_vec()
    }

    /// A member that resigned WITH an anchor is `MemberResigned (Just anchor)`: the anchor the
    /// `ResignCommitteeColdKey` certificate carried, not `Nothing`.
    #[test]
    fn committee_members_state_reports_the_resignation_anchor() {
        use dugite_primitives::transaction::Certificate;
        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeColdResign {
                cold_credential: cold,
                anchor: Some(resign_anchor()),
            }],
        );
        let rows = committee_members_reply(&ls, &[], &[], Some(next_with(&[(0, [0xC0; 28], 500)])));
        assert_eq!(
            rows,
            vec![MemberRow {
                cold: (0, vec![0xC0; 28]),
                hot_status: 2,
                hot: None,
                anchor: Some((
                    "https://example.com/resign.json".to_string(),
                    vec![0xAB; 32]
                )),
                member_status: 0,
                expiry: Some(500),
                next_change: 2,
            }]
        );
        // `[2, [[url, hash]]]`, byte for byte.
        let mut want = vec![0x82, 0x02, 0x81, 0x82, 0x78, 31];
        want.extend_from_slice(b"https://example.com/resign.json");
        want.extend_from_slice(&[0x58, 0x20]);
        want.extend_from_slice(&[0xAB; 32]);
        assert_eq!(raw_hot_cred_auth_status(&ls), want);
    }

    /// A member that resigned WITHOUT an anchor is `MemberResigned Nothing`: `[2, []]`.
    #[test]
    fn committee_members_state_reports_no_anchor_for_a_resignation_without_one() {
        use dugite_primitives::transaction::Certificate;
        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![Certificate::CommitteeColdResign {
                cold_credential: cold,
                anchor: None,
            }],
        );
        let rows = committee_members_reply(&ls, &[], &[], None);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].hot_status, &rows[0].anchor), (2, &None));
        assert_eq!(raw_hot_cred_auth_status(&ls), vec![0x82, 0x02, 0x80]);
    }

    /// Resign with an anchor, then authorise a hot key again. Upstream GOVCERT refuses the
    /// second certificate (`checkAndOverwriteCommitteeMemberState` fails with
    /// `ConwayCommitteeHasPreviouslyResigned`), so the committee state still holds
    /// `CommitteeMemberResigned (SJust anchor)`. Applied without validation the resignation
    /// still wins: the reply is `MemberResigned (Just anchor)`, the new hot key is not reported,
    /// and a hot-key filter naming it selects nothing.
    #[test]
    fn committee_members_state_keeps_the_anchor_after_a_reauthorisation() {
        use dugite_primitives::transaction::Certificate;
        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let hot = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![
                Certificate::CommitteeHotAuth {
                    cold_credential: cold.clone(),
                    hot_credential: hot.clone(),
                },
                Certificate::CommitteeColdResign {
                    cold_credential: cold.clone(),
                    anchor: Some(resign_anchor()),
                },
                Certificate::CommitteeHotAuth {
                    cold_credential: cold,
                    hot_credential: hot,
                },
            ],
        );
        let next = Some(next_with(&[(0, [0xC0; 28], 500)]));
        let rows = committee_members_reply(&ls, &[], &[], next.clone());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hot_status, 2, "the resignation wins");
        assert_eq!(rows[0].hot, None);
        assert_eq!(
            rows[0].anchor,
            Some((
                "https://example.com/resign.json".to_string(),
                vec![0xAB; 32]
            ))
        );
        assert!(committee_members_reply(&ls, &[(0, [0xBB; 28])], &[], next).is_empty());
    }

    fn hex_bytes(h: &str) -> Vec<u8> {
        (0..h.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The raw bytes of one member of a `Map ColdCredential CommitteeMemberState`: its key and
    /// the first three fields of its value (`NextEpochChange` left out).
    fn member_key_and_three_fields(map: &[u8], cold_hash: &[u8]) -> Vec<u8> {
        let mut dec = minicbor::Decoder::new(map);
        let n = dec.map().unwrap().unwrap();
        for _ in 0..n {
            let key_start = dec.position();
            dec.skip().unwrap();
            let key = &map[key_start..dec.position()];
            dec.array().unwrap();
            let val_start = dec.position();
            for _ in 0..3 {
                dec.skip().unwrap();
            }
            let val_end = dec.position();
            dec.skip().unwrap();
            if key.ends_with(cold_hash) {
                let mut out = key.to_vec();
                out.extend_from_slice(&map[val_start..val_end]);
                return out;
            }
        }
        panic!("member not found");
    }

    /// cardano-ledger's own golden (`HASKELL_COMMITTEE_MEMBERS_STATE_GOLDEN`) holds two resigned
    /// members: a SCRIPT cold credential outside the committee that resigned with the anchor
    /// `https://example.com`, and a key cold credential in the committee (expiry 300, epoch 150)
    /// that resigned without one. dugite's bytes for both, reached through the live cert handler,
    /// the snapshot builder and the real encoder, must equal Haskell's.
    #[test]
    fn committee_members_state_resigned_members_match_the_haskell_golden() {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        use crate::node::n2c_query::QueryResult;
        use dugite_primitives::transaction::Certificate;

        let golden = hex_bytes(HASKELL_COMMITTEE_MEMBERS_STATE_GOLDEN);
        let mut gd = minicbor::Decoder::new(&golden);
        assert_eq!(gd.array().unwrap(), Some(2));
        gd.skip().unwrap(); // the first (empty) state
        assert_eq!(gd.array().unwrap(), Some(3));
        let golden_map = &golden[gd.position()..];

        let with_anchor = hex_bytes("b16b56f5ec064be6ac3cab6035efae86b366cc3dc4a0d571603d70e5");
        let without_anchor = hex_bytes("65fc709a5e019b8aba76f6977c1c8770e4b36fa76f434efc588747b7");
        let mut anchor_hash = [0u8; 32];
        anchor_hash.copy_from_slice(&hex_bytes(
            "03170a2e7597b7b7e3d84c05391d139a62b157e78786d8c082f29dcf4c111314",
        ));
        let to28 = |v: &[u8]| {
            let mut b = [0u8; 28];
            b.copy_from_slice(v);
            Hash28::from_bytes(b)
        };
        let script_cold = Credential::Script(to28(&with_anchor));
        let key_cold = Credential::VerificationKey(to28(&without_anchor));

        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epoch = EpochNo(150);
        Arc::make_mut(&mut ls.gov.governance)
            .committee_expiration
            .insert(key_cold.to_typed_hash32(), EpochNo(300));
        apply_committee_certs(
            &mut ls,
            vec![
                Certificate::CommitteeColdResign {
                    cold_credential: script_cold,
                    anchor: Some(Anchor {
                        url: "https://example.com".to_string(),
                        data_hash: Hash32::from_bytes(anchor_hash),
                    }),
                },
                Certificate::CommitteeColdResign {
                    cold_credential: key_cold,
                    anchor: None,
                },
            ],
        );
        let snapshot = build_committee_snapshot(&ls);
        let encoded = encode_query_result(&QueryResult::CommitteeState(
            snapshot,
            None,
            Default::default(),
        ));
        let ours = strip_wrappers_for_test(&encoded);
        let mut od = minicbor::Decoder::new(&ours);
        assert_eq!(od.array().unwrap(), Some(3));
        let our_map = &ours[od.position()..];

        for cold in [&with_anchor, &without_anchor] {
            assert_eq!(
                hex::encode(member_key_and_three_fields(our_map, cold)),
                hex::encode(member_key_and_three_fields(golden_map, cold)),
                "member {}: dugite's bytes must equal Haskell's golden bytes",
                hex::encode(cold)
            );
        }
    }

    /// `DebugEpochState`'s `vsCommitteeState` is `csCommitteeCreds` itself: every
    /// `CommitteeAuthorization` the committee state holds, `CommitteeMemberResigned` with its
    /// `StrictMaybe Anchor` (`[1, [[url, hash]]]`, cardano-ledger rev 95b369053fd3
    /// `State/CertState.hs` L308-325), and entries of credentials outside the live committee.
    #[test]
    fn debug_epoch_state_committee_state_carries_the_anchor_and_every_entry() {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        use crate::node::n2c_query::QueryResult;
        use dugite_primitives::transaction::Certificate;

        let cold = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let outsider = Credential::VerificationKey(Hash28::from_bytes([0xD0; 28]));
        let mut ls = committee_ledger_with_member(&cold);
        apply_committee_certs(
            &mut ls,
            vec![
                Certificate::CommitteeColdResign {
                    cold_credential: cold,
                    anchor: Some(resign_anchor()),
                },
                Certificate::CommitteeHotAuth {
                    cold_credential: outsider,
                    hot_credential: Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
                },
            ],
        );
        let result = QueryResult::DebugEpochState {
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
            committee: Box::new(build_committee_snapshot(&ls)),
            gen_delegs: vec![],
            non_myopic: Box::default(),
        };
        let encoded = encode_query_result(&result);
        let inner = strip_wrappers_for_test(&encoded);
        let mut dec = minicbor::Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(4)); // EpochState
        dec.skip().unwrap(); // ChainAccountState
        assert_eq!(dec.array().unwrap(), Some(3)); // LedgerState
        assert_eq!(dec.array().unwrap(), Some(3)); // CertState
        assert_eq!(dec.array().unwrap(), Some(3)); // VState
        dec.skip().unwrap(); // vsDReps
        let start = dec.position();
        dec.skip().unwrap();
        let got = &inner[start..dec.position()];

        let mut want = vec![0xa2];
        // [0, C0..] -> CommitteeMemberResigned (SJust anchor)
        want.extend_from_slice(&[0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0xC0; 28]);
        want.extend_from_slice(&[0x82, 0x01, 0x81, 0x82, 0x78, 31]);
        want.extend_from_slice(b"https://example.com/resign.json");
        want.extend_from_slice(&[0x58, 0x20]);
        want.extend_from_slice(&[0xAB; 32]);
        // [0, D0..] -> CommitteeHotCredential [0, BB..]
        want.extend_from_slice(&[0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0xD0; 28]);
        want.extend_from_slice(&[0x82, 0x00, 0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0xBB; 28]);
        assert_eq!(hex::encode(got), hex::encode(&want));
    }

    fn next_with(
        members: &[(u8, [u8; 28], u64)],
    ) -> crate::node::n2c_query::types::NextCommitteeData {
        crate::node::n2c_query::types::NextCommitteeData {
            members: members
                .iter()
                .map(|(t, h, e)| ((*t, h.to_vec()), *e))
                .collect(),
            threshold: (2, 3),
        }
    }

    // ─── GetPoolState: future pool params and each pool's own deposit ───────────
    //
    // `mkQueryPoolStateResult` (cardano-ledger rev 95b369053fd3 `Api/State/Query.hs` L501-508):
    // `qpsrFutureStakePoolParams = f $ psFutureStakePoolParams ps` and `qpsrDeposits =
    // Map.map (fromCompact . spsDeposit) restrictedStakePools`.

    fn pool_registration_cert(
        operator: Hash28,
        pledge: u64,
    ) -> dugite_primitives::transaction::Certificate {
        use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
        use dugite_primitives::value::Lovelace;
        Certificate::PoolRegistration(PoolParams {
            operator,
            vrf_keyhash: dugite_primitives::hash::Hash32::from_bytes([0x77; 32]),
            pledge: Lovelace(pledge),
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator: 1,
                denominator: 100,
            },
            reward_account: [vec![0xe0u8], vec![0x55; 28]].concat(),
            pool_owners: vec![],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        })
    }

    /// `GetPoolState` through the real handler and the real encoder:
    /// `(pool id -> pledge)` of the current and the future params, and the deposits.
    async fn pool_state_reply(
        h: &crate::node::era_tag_tests::Harness,
        filter: Option<&[u8; 28]>,
    ) -> (
        Vec<(Vec<u8>, u64)>,
        Vec<(Vec<u8>, u64)>,
        Vec<(Vec<u8>, u64)>,
    ) {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        h.node.update_query_state().await;
        // `[3, [0, [0, [6, [19, <Maybe (Set pool)>]]]]]`: Conway `GetPoolState`.
        let mut q = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x82, 0x13];
        match filter {
            None => q.push(0x80),
            Some(id) => q.extend(
                [0x81, 0xd9, 0x01, 0x02, 0x81, 0x58, 0x1c]
                    .into_iter()
                    .chain(id.iter().copied()),
            ),
        }
        let result = h.node.query_handler.read().await.handle_query_cbor(&q);
        let inner = strip_wrappers_for_test(&encode_query_result(&result));
        let mut dec = minicbor::Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(4));
        let pledges = |dec: &mut minicbor::Decoder<'_>| {
            let n = dec.map().unwrap().expect("definite");
            (0..n)
                .map(|_| {
                    let id = dec.bytes().unwrap().to_vec();
                    assert_eq!(dec.array().unwrap(), Some(9));
                    dec.skip().unwrap(); // operator
                    dec.skip().unwrap(); // vrf
                    let pledge = dec.u64().unwrap();
                    for _ in 0..6 {
                        dec.skip().unwrap();
                    }
                    (id, pledge)
                })
                .collect::<Vec<_>>()
        };
        let current = pledges(&mut dec);
        let future = pledges(&mut dec);
        dec.skip().unwrap(); // retiring
        let n = dec.map().unwrap().expect("definite");
        let deposits = (0..n)
            .map(|_| (dec.bytes().unwrap().to_vec(), dec.u64().unwrap()))
            .collect();
        (current, future, deposits)
    }

    /// A pool re-registered this epoch is in `futurePoolParams` (its new pledge) while
    /// `poolParams` still shows the old one; a pool that registered before a `poolDeposit`
    /// change reports the deposit it paid, not the new one. Real certificate handler, real
    /// `update_query_state`, real query handler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pool_state_reports_future_params_and_each_pools_own_deposit() {
        let mut h = crate::node::era_tag_tests::Harness::new_with(
            10,
            40,
            dugite_storage::StorageConfig::default(),
        )
        .await;
        let _ = h.bootstrap(dugite_primitives::era::Era::Conway, 10).await;
        let (a, b) = (
            Hash28::from_bytes([0xA1; 28]),
            Hash28::from_bytes([0xB2; 28]),
        );
        {
            let mut ls = h.node.ledger_state.write().await;
            ls.epochs.protocol_params.pool_deposit =
                dugite_primitives::value::Lovelace(500_000_000);
            apply_committee_certs(&mut ls, vec![pool_registration_cert(a, 1_000)]);
            // The deposit changes by governance; a second pool registers at the new one.
            ls.epochs.protocol_params.pool_deposit =
                dugite_primitives::value::Lovelace(600_000_000);
            apply_committee_certs(&mut ls, vec![pool_registration_cert(b, 2_000)]);
            // Pool A re-registers (a new pledge): staged for the next epoch boundary.
            apply_committee_certs(&mut ls, vec![pool_registration_cert(a, 9_000)]);
        }
        let (current, future, deposits) = pool_state_reply(&h, None).await;
        let a_id = a.as_ref().to_vec();
        let b_id = b.as_ref().to_vec();
        assert!(
            current.contains(&(a_id.clone(), 1_000)),
            "A is still on its old params: {current:?}"
        );
        assert!(current.contains(&(b_id.clone(), 2_000)));
        assert_eq!(
            future,
            vec![(a_id.clone(), 9_000)],
            "A's re-registration is staged"
        );
        assert!(
            deposits.contains(&(a_id.clone(), 500_000_000)),
            "A paid the old deposit: {deposits:?}"
        );
        assert!(
            deposits.contains(&(b_id.clone(), 600_000_000)),
            "B paid the new one: {deposits:?}"
        );

        // The filter restricts every map (`f`): asking for B alone leaves no future params.
        let (current, future, deposits) = pool_state_reply(&h, Some(&[0xB2; 28])).await;
        assert_eq!(current, vec![(b_id.clone(), 2_000)]);
        assert!(future.is_empty());
        assert_eq!(deposits, vec![(b_id, 600_000_000)]);
    }

    /// A bootstrapped Conway harness whose `poolDeposit` is `deposit`.
    async fn pool_state_harness(deposit: u64) -> crate::node::era_tag_tests::Harness {
        let mut h = crate::node::era_tag_tests::Harness::new_with(
            10,
            40,
            dugite_storage::StorageConfig::default(),
        )
        .await;
        let _ = h.bootstrap(dugite_primitives::era::Era::Conway, 10).await;
        h.node
            .ledger_state
            .write()
            .await
            .epochs
            .protocol_params
            .pool_deposit = dugite_primitives::value::Lovelace(deposit);
        h
    }

    /// After the epoch boundary the staged re-registration is the current params, the future map
    /// is empty, and the deposit is still the one paid at the first registration: POOLREAP
    /// activates the future params with `mkStakePoolState e (currentState ^. spsDepositL) …`
    /// (cardano-ledger rev 95b369053fd3, `Shelley/Rules/PoolReap.hs` L152-166). Real certificate
    /// handler, real epoch transition, real query handler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pool_state_after_the_boundary_activates_future_params_and_keeps_the_deposit() {
        let h = pool_state_harness(500_000_000).await;
        let a = Hash28::from_bytes([0xA1; 28]);
        {
            let mut ls = h.node.ledger_state.write().await;
            apply_committee_certs(&mut ls, vec![pool_registration_cert(a, 1_000)]);
            ls.epochs.protocol_params.pool_deposit =
                dugite_primitives::value::Lovelace(600_000_000);
            apply_committee_certs(&mut ls, vec![pool_registration_cert(a, 9_000)]);
        }
        let a_id = a.as_ref().to_vec();
        let (_, future, _) = pool_state_reply(&h, None).await;
        assert_eq!(
            future,
            vec![(a_id.clone(), 9_000)],
            "staged before the boundary"
        );

        {
            let mut ls = h.node.ledger_state.write().await;
            let next = EpochNo(ls.epoch.0 + 1);
            ls.process_epoch_transition(next);
        }
        let (current, future, deposits) = pool_state_reply(&h, None).await;
        assert_eq!(
            current,
            vec![(a_id.clone(), 9_000)],
            "the new params are current"
        );
        assert!(future.is_empty(), "nothing is staged any more: {future:?}");
        assert_eq!(
            deposits,
            vec![(a_id, 500_000_000)],
            "the deposit paid at the first registration survives the boundary"
        );
    }

    /// A pool that retires and later registers again pays the `poolDeposit` in force at the new
    /// registration: POOLREAP removes the pool and its deposit, and the next registration is a
    /// new one, `mkStakePoolState cEpoch (pp ^. ppPoolDepositCompactL) …`
    /// (cardano-ledger rev 95b369053fd3, `Shelley/Rules/Pool.hs` L275).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pool_state_a_retired_pool_that_registers_again_pays_the_current_deposit() {
        use dugite_primitives::transaction::Certificate;
        let h = pool_state_harness(500_000_000).await;
        let a = Hash28::from_bytes([0xA1; 28]);
        {
            let mut ls = h.node.ledger_state.write().await;
            apply_committee_certs(&mut ls, vec![pool_registration_cert(a, 1_000)]);
            let next = EpochNo(ls.epoch.0 + 1);
            apply_committee_certs(
                &mut ls,
                vec![Certificate::PoolRetirement {
                    pool_hash: a,
                    epoch: next.0,
                }],
            );
            ls.process_epoch_transition(next);
        }
        let (current, future, deposits) = pool_state_reply(&h, None).await;
        assert!(
            current.is_empty() && future.is_empty() && deposits.is_empty(),
            "A is reaped: {current:?} {future:?} {deposits:?}"
        );

        let a_id = a.as_ref().to_vec();
        {
            let mut ls = h.node.ledger_state.write().await;
            ls.epochs.protocol_params.pool_deposit =
                dugite_primitives::value::Lovelace(600_000_000);
            apply_committee_certs(&mut ls, vec![pool_registration_cert(a, 3_000)]);
        }
        let (current, future, deposits) = pool_state_reply(&h, None).await;
        assert_eq!(current, vec![(a_id.clone(), 3_000)]);
        assert!(
            future.is_empty(),
            "a registration after reaping is not staged"
        );
        assert_eq!(
            deposits,
            vec![(a_id, 600_000_000)],
            "the new registration pays the current poolDeposit"
        );
    }

    // ─── sort_reward_wire_entries (#1071) ──────────────────────────────────

    /// Leader-before-member, then ascending pool id — matching
    /// `RewardEntry::ord_key` exactly. An earlier draft of this sort
    /// inverted the `is_member` comparison (sorting member-before-leader);
    /// this pins the correct direction so that mistake cannot silently
    /// return.
    #[test]
    fn sort_reward_wire_entries_orders_leader_before_member_then_by_pool() {
        use crate::node::n2c_query::types::RewardWireEntry;

        let mut entries = vec![
            RewardWireEntry {
                is_member: true,
                pool_id: vec![0x02],
                amount: 1,
            },
            RewardWireEntry {
                is_member: false,
                pool_id: vec![0x99],
                amount: 2,
            },
            RewardWireEntry {
                is_member: true,
                pool_id: vec![0x01],
                amount: 3,
            },
        ];
        super::sort_reward_wire_entries(&mut entries);

        assert!(
            !entries[0].is_member,
            "the leader reward must sort first regardless of pool id"
        );
        assert_eq!(entries[0].pool_id, vec![0x99]);
        assert!(entries[1].is_member && entries[2].is_member);
        assert_eq!(
            entries[1].pool_id,
            vec![0x01],
            "member entries break ties by ascending pool id"
        );
        assert_eq!(entries[2].pool_id, vec![0x02]);
    }

    // ─── sort_reward_wire_credentials (#1071 follow-up) ────────────────────

    /// `rs`'s outer map must sort `ScriptHashObj` credentials BEFORE every
    /// `KeyHashObj` credential, regardless of hash bytes — the OPPOSITE of
    /// the numeric wire discriminator (0=key, 1=script) — because
    /// `ScriptHashObj` is `Credential`'s first data constructor upstream and
    /// its derived `Ord` compares by constructor declaration order first
    /// (oracle-verified against `Cardano.Ledger.Credential`, pinned revision
    /// `faa7a9dc347697b11d4da5b7818b1731e11aeeef`; mirrors
    /// `dugite_primitives::credentials::Credential::cmp_ledger`, which
    /// implements the identical rule for an unrelated call site).
    ///
    /// No real `nesRu` capture in `tests/fixtures/nesru/` contains a script
    /// staking credential (the seeding devnet used only key-hash credentials),
    /// so this direction is deliberately synthetic rather than fixture-
    /// derived — labelled as such rather than presented as a capture. The
    /// hash bytes are chosen so a NAIVE lexicographic `Vec<u8>` compare over
    /// the full 32-byte key (i.e. comparing byte 28 LAST, and numerically
    /// rather than by rank when it does) would produce the OPPOSITE order —
    /// this is the case that discriminates the fix from the bug it replaces.
    #[test]
    fn sort_reward_wire_credentials_sorts_script_before_keyhash() {
        use crate::node::n2c_query::types::RewardWireEntry;

        let dummy_entries = || {
            vec![RewardWireEntry {
                is_member: true,
                pool_id: vec![0u8; 28],
                amount: 1,
            }]
        };

        // Key credential whose hash bytes are numerically SMALLER than the
        // script credential's — a naive byte-major compare (ignoring the
        // discriminator's RANK) would put this FIRST. It must not.
        let mut key_cred = vec![0x00u8; 28];
        key_cred.push(0x00); // KeyHashObj
                             // Script credential, numerically LARGER hash — must still sort
                             // first, because ScriptHashObj outranks KeyHashObj regardless of
                             // hash bytes.
        let mut script_cred = vec![0xffu8; 28];
        script_cred.push(0x01); // ScriptHashObj

        let mut rs = vec![
            (key_cred.clone(), dummy_entries()),
            (script_cred.clone(), dummy_entries()),
        ];
        super::sort_reward_wire_credentials(&mut rs);

        assert_eq!(
            rs[0].0, script_cred,
            "ScriptHashObj must sort BEFORE KeyHashObj even with a \
             numerically larger hash — Credential's derived Ord compares \
             the constructor tag first, not the hash bytes"
        );
        assert_eq!(rs[1].0, key_cred);
    }

    /// Within one discriminator, ties break on ascending hash bytes — two
    /// script credentials, or two key credentials, sort exactly like a plain
    /// byte compare on bytes `0..28`.
    #[test]
    fn sort_reward_wire_credentials_breaks_ties_by_ascending_hash_within_a_discriminator() {
        use crate::node::n2c_query::types::RewardWireEntry;

        let dummy_entries = || {
            vec![RewardWireEntry {
                is_member: true,
                pool_id: vec![0u8; 28],
                amount: 1,
            }]
        };

        let mut key_hi = vec![0xffu8; 28];
        key_hi.push(0x00);
        let mut key_lo = vec![0x01u8; 28];
        key_lo.push(0x00);

        let mut rs = vec![
            (key_hi.clone(), dummy_entries()),
            (key_lo.clone(), dummy_entries()),
        ];
        super::sort_reward_wire_credentials(&mut rs);

        assert_eq!(
            rs[0].0, key_lo,
            "ascending hash within the same discriminator"
        );
        assert_eq!(rs[1].0, key_hi);
    }

    // ─── query_drep_expiry ───────────────────────────────────────────────────
    //
    // #912: `GetDRepState` reported `registered_epoch + drep_activity` instead
    // of the stored `drep_expiry`, and skipped the query-time dormant refund
    // that Haskell's `queryDRepState` applies.  `drepExpiry` gates DRep
    // activity, and an expired DRep drops out of the voting distribution, so a
    // divergence here can become a ratification divergence.

    /// A DRep whose stored expiry has moved away from `registered_epoch +
    /// drep_activity` — i.e. one that has since received an `UpdateDRep`
    /// certificate or cast a vote.  This is exactly the shape that #912
    /// mis-reported.
    fn drep_with(registered_epoch: u64, drep_expiry: u64) -> DRepRegistration {
        DRepRegistration {
            credential: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
            deposit: Lovelace(500_000_000),
            anchor: None,
            registered_epoch: EpochNo(registered_epoch),
            drep_expiry: EpochNo(drep_expiry),
            active: true,
            delegs: Default::default(),
        }
    }

    /// `GetDRepStakeDistr` from LEDGER STATE to wire bytes: a script DRep in
    /// the frozen `psDRepDistr` is `[1, hash]`. The call site hard-coded
    /// `drep_type: 0`, so it came out as `DRepKeyHash`.
    #[test]
    fn drep_stake_distr_from_ledger_reports_script_drep_as_script_hash() {
        use dugite_primitives::transaction::DRep;
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let script_drep = Hash28::from_bytes([0x3d; 28]);
        let staker = Credential::VerificationKey(Hash28::from_bytes([0x01; 28]));
        ls.certs
            .reward_accounts
            .insert(staker.to_typed_hash32(), Lovelace(7));
        {
            let gov = Arc::make_mut(&mut ls.gov.governance);
            let mut reg = drep_with(0, 200);
            reg.credential = Credential::Script(script_drep);
            let target = DRep::ScriptHash(script_drep);
            gov.dreps.insert(target.credential_hash32().unwrap(), reg);
            gov.vote_delegations
                .insert(staker.to_typed_hash32(), target);
        }
        ls.freeze_prior_boundary_pulser();

        let entries = build_drep_stake_distr(&ls);
        let reply = crate::node::n2c_query::encode_query_result(
            &crate::node::n2c_query::QueryResult::DRepStakeDistr(entries),
        );
        let mut want = vec![0xa1, 0x82, 0x01, 0x58, 0x1c]; // map(1) [1, bytes(28)
        want.extend([0x3d; 28]);
        want.push(0x07); // Coin 7
        assert_eq!(
            hex::encode(crate::node::n2c_query::encoding::strip_wrappers_for_test(
                &reply
            )),
            hex::encode(want)
        );
    }

    /// A credential that deregistered AFTER a snapshot was taken is still in
    /// that snapshot, and it is still a script credential. The live
    /// `script_stake_credentials` set no longer holds it, so the old lookup
    /// reported it as `KeyHashObj`.
    #[test]
    fn snapshot_stake_data_keeps_script_type_of_a_deregistered_credential() {
        let ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let script = Credential::Script(Hash28::from_bytes([0x5e; 28])).to_typed_hash32();
        assert!(!ls.certs.script_stake_credentials.contains(&script));
        let pool = Hash28::from_bytes([0x90; 28]);
        let mut snap = dugite_ledger::state::StakeSnapshot::empty(EpochNo(3));
        snap.delegations = Arc::new([(script, pool)].into_iter().collect());
        snap.stake_distribution = Arc::new([(script, Lovelace(11))].into_iter().collect());

        let data = build_snapshot_stake_data(&snap);
        assert_eq!(data.stake_entries, [(1, [0x5e; 28], 11, [0x90; 28])]);
    }

    /// The other live-state call sites: a script stake credential keeps its
    /// type in the account, deposit and vote-delegatee rows.
    #[test]
    fn account_rows_from_ledger_keep_the_credential_type() {
        use dugite_primitives::transaction::DRep;
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let script = Credential::Script(Hash28::from_bytes([0x5e; 28])).to_typed_hash32();
        let key = Credential::VerificationKey(Hash28::from_bytes([0x4b; 28])).to_typed_hash32();
        for c in [script, key] {
            ls.certs.reward_accounts.insert(c, Lovelace(0));
            ls.certs.stake_key_deposits.insert(c, 2_000_000);
            Arc::make_mut(&mut ls.gov.governance)
                .vote_delegations
                .insert(c, DRep::Abstain);
        }
        let type_of = |hash: &[u8]| u8::from(hash == [0x5e; 28]);

        let addrs = build_stake_addresses(&ls);
        assert_eq!(addrs.len(), 2);
        for a in &addrs {
            assert_eq!(a.credential_type, type_of(&a.credential_hash));
        }
        let deposits = build_stake_deleg_deposits(&ls);
        assert_eq!(deposits.len(), 2);
        for d in &deposits {
            assert_eq!(d.credential_type, type_of(&d.credential_hash));
        }
        let delegatees = build_vote_delegatees(&ls);
        assert_eq!(delegatees.len(), 2);
        for v in &delegatees {
            assert_eq!(v.credential_type, type_of(&v.credential_hash));
        }
        let groups = build_drep_delegations(&ls);
        assert_eq!(groups.len(), 1);
        let mut creds = groups[0].credentials.clone();
        creds.sort();
        assert_eq!(creds, [(0, [0x4b; 28]), (1, [0x5e; 28])]);
    }

    /// `GetDRepState` from LEDGER STATE to wire bytes: a script stake
    /// credential delegating its vote must come out as `[1, hash]`, and the
    /// set must be in `Credential`'s ledger order (script first).
    ///
    /// The delegators are put in `delegs` under the key the ledger itself writes
    /// (`Credential::to_typed_hash32`), so byte 28 is exactly what block apply and
    /// snapshot import leave there.
    #[test]
    fn drep_state_from_ledger_keeps_each_delegator_credential_type() {
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0x11; 28]));
        let script_staker = Credential::Script(Hash28::from_bytes([0xf0; 28]));
        let key_staker = Credential::VerificationKey(Hash28::from_bytes([0x01; 28]));
        {
            let gov = Arc::make_mut(&mut ls.gov.governance);
            let mut drep = drep_with(0, 200);
            for staker in [&key_staker, &script_staker] {
                drep.delegs.insert(staker.to_typed_hash32());
            }
            gov.dreps.insert(drep_cred.to_typed_hash32(), drep);
        }

        let dreps = build_drep_snapshots(&ls);
        let reply = crate::node::n2c_query::encode_query_result(
            &crate::node::n2c_query::QueryResult::DRepState(dreps),
        );

        let cred = |tag: u8, fill: u8| {
            let mut v = vec![0x82, tag, 0x58, 0x1c];
            v.extend([fill; 28]);
            v
        };
        let mut want = vec![0xa1]; // map(1)
        want.extend(cred(0, 0x11)); // DRep: KeyHashObj
        want.push(0x84); // DRepState array(4)
        want.extend([0x18, 0xc8]); // drepExpiry 200
        want.push(0x80); // SNothing anchor
        want.extend([0x1a, 0x1d, 0xcd, 0x65, 0x00]); // deposit 500 ADA
        want.extend([0xd9, 0x01, 0x02, 0x82]); // tag(258) array(2)
        want.extend(cred(1, 0xf0)); // ScriptHashObj first
        want.extend(cred(0, 0x01)); // then KeyHashObj
        assert_eq!(
            hex::encode(crate::node::n2c_query::encoding::strip_wrappers_for_test(
                &reply
            )),
            hex::encode(want)
        );
    }

    fn inputs(ls: &LedgerState) -> RewardUpdateInputs {
        ls.reward_update_inputs().expect("a pulser")
    }

    /// A ledger holding a pulser frozen at the mark, with `go` carrying one pool and three
    /// delegators and the fold built from it.
    fn pulsing_ledger() -> LedgerState {
        use dugite_ledger::state::reward_pulser::{
            FreeVars, PulsingRewUpdate, RewardFold, RewardSnapShot,
        };
        use dugite_ledger::state::{PoolRegistration, StakeSnapshot};
        use std::collections::{HashMap, HashSet};

        let pool_id = Hash28::from_bytes([0x60; 28]);
        let creds: Vec<Hash32> = (0..3u8)
            .map(|i| Hash28::from_bytes([0x61 + i; 28]).to_hash32_padded())
            .collect();
        let delegations: HashMap<Hash32, Hash28> = creds.iter().map(|c| (*c, pool_id)).collect();
        let stake: HashMap<Hash32, Lovelace> = creds
            .iter()
            .map(|c| (*c, Lovelace(1_000_000_000)))
            .collect();
        let mut reward_account = vec![0xe0u8];
        reward_account.extend_from_slice(&[0x70; 28]);
        let reg = PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::from_bytes([0xee; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account,
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        let go = StakeSnapshot {
            delegations: Arc::new(delegations.clone()),
            pool_stake: [(pool_id, Lovelace(3_000_000_000))].into_iter().collect(),
            pool_params: Arc::new([(pool_id, reg)].into_iter().collect()),
            stake_distribution: Arc::new(stake),
            ..StakeSnapshot::empty(EpochNo(10))
        };
        let params = ProtocolParameters::mainnet_defaults();
        let mut ls = LedgerState::new(params.clone());
        ls.epochs.snapshots.go = Some(go);
        ls.epochs.snapshots.bprev_blocks_by_pool =
            Arc::new([(pool_id, 10u64)].into_iter().collect());
        ls.epochs.prev_protocol_params = params;
        ls.epochs.prev_protocol_version_major = 11;
        ls.epochs.rupd_fold.exact_from_mark = true;
        ls.epochs.rupd_fold.fold = Some(RewardFold::new(&delegations));
        ls.epochs.rupd_snapshot = Some(PulsingRewUpdate::Pulsing(Box::new(RewardSnapShot {
            fees: dugite_primitives::value::Pot(7),
            protocol_version: (11, 0),
            non_myopic: Default::default(),
            delta_r1: Lovelace(0),
            r: Lovelace(1_000_000_000),
            delta_t1: Lovelace(0),
            likelihoods: HashMap::new(),
            leaders: HashMap::new(),
            free_vars: FreeVars {
                addrs_rew: Some(Arc::new(creds.iter().copied().collect::<HashSet<_>>())),
                total_stake: 10_000_000_000_000,
                prot_ver: (11, 0),
            },
        })));
        // The frozen monetary terms move with the wire mirror, as `apply.rs` sets them.
        ls.epochs.rupd_monetary = ls
            .epochs
            .rupd_snapshot
            .as_ref()
            .map(|s| s.snapshot().monetary_step());
        ls
    }

    /// The `Pulsing` arm is built from the ledger's frozen pulser: the go snapshot's own
    /// record for `poolPs`, the frozen account set and total stake, the balance still to fold.
    #[test]
    fn pulsing_reward_update_is_read_from_the_ledgers_pulser() {
        use crate::node::n2c_query::types::PossibleRewardUpdateSnapshot;
        let mut ls = pulsing_ledger();
        let pool_id = vec![0x60u8; 28];
        let snap_go = crate::node::n2c_query::SnapshotStakeData {
            epoch: 0,
            leios: Default::default(),
            stake_entries: vec![],
            pool_entries: vec![crate::node::n2c_query::PoolSnapshotEntry {
                pool_id: pool_id.clone(),
                stake: 3_000_000_000,
                ratio_num: 1,
                ratio_den: 1,
                vrf_keyhash: vec![0xee; 32],
                margin_den: 1,
                num_delegators: 3,
                account_hash28: vec![0x70; 28],
                ..Default::default()
            }],
        };
        let Some(PossibleRewardUpdateSnapshot::Pulsing(p)) =
            build_pulsing_reward_update(&inputs(&ls), &snap_go, 1)
        else {
            panic!("a pulser this process froze is reported as Pulsing");
        };
        assert_eq!(
            (p.fees, p.rew_prot_ver, p.total_stake),
            (7, (11, 0), 10_000_000_000_000)
        );
        assert_eq!(p.addrs_rew.len(), 3, "fvAddrsRew is the frozen account set");
        assert_eq!(p.balance.len(), 3, "nothing folded yet");
        assert!(p
            .balance
            .iter()
            .all(|b| b.2 == 1_000_000_000 && b.3 == pool_id));
        assert_eq!(p.pool_reward_info.len(), 1);
        assert_eq!(p.pool_reward_info[0].pool_ps, snap_go.pool_entries[0]);
        assert_eq!(p.pool_reward_info[0].blocks, 10);
        assert_eq!(p.pool_reward_info[0].relative_stake, (3, 10_000));
        assert_eq!(
            p.leaders.len(),
            1,
            "the pool's operator is owed a leader reward"
        );
        assert!(p.accum.is_empty() && p.recent.is_empty());

        // A restored state's dropped fold is rebuilt where the state records it: the
        // same `nesRu` on the wire (the frozen account set is a set, sorted there).
        let mut restored = pulsing_ledger();
        restored.epochs.rupd_fold = Default::default();
        let wire = |ls: &LedgerState| {
            let ru = build_pulsing_reward_update(&inputs(ls), &snap_go, 1).expect("reported");
            let mut buf = Vec::new();
            crate::node::n2c_query::encoding::encode_possible_reward_update(
                &mut minicbor::Encoder::new(&mut buf),
                &ru,
            );
            buf
        };
        assert_eq!(wire(&restored), wire(&ls));
        // So is that of the copy queries are answered from, which has no fold.
        assert_eq!(wire(&ls.clone_for_queries()), wire(&ls));
        ls.epochs.rupd_pulses = 1;
        let mut pulsed = ls.clone_for_queries();
        assert_ne!(wire(&pulsed), wire(&ls), "control: the position matters");
        pulsed.epochs.rupd_pulses = 0;
        assert_eq!(wire(&pulsed), wire(&ls));
        // Nor is a pool the go snapshot does not carry: the record would have to be invented.
        let empty_go = crate::node::n2c_query::SnapshotStakeData::default();
        assert_eq!(
            build_pulsing_reward_update(&inputs(&ls), &empty_go, 1),
            None
        );
    }

    /// Making a state does not compute the reward update; the first query that reports it
    /// does, once for all holders of the state. Until then the state shares with the ledger
    /// only what is frozen.
    #[test]
    fn the_reward_update_is_computed_by_the_first_query_that_asks() {
        use crate::node::n2c_query::protocol::handle_debug_new_epoch_state;
        use crate::node::n2c_query::types::QueryResult;
        use crate::node::n2c_query::NodeStateSnapshot;
        let ls = pulsing_ledger();
        let holders = |ls: &LedgerState| {
            let go = ls.epochs.snapshots.go.as_ref().unwrap();
            // Above version 6 the frozen accounts are in the pulser, and `rupd_addrs_rew`
            // is `None`.
            let pulser = ls.epochs.rupd_snapshot.as_ref().unwrap().snapshot();
            [
                Arc::strong_count(&go.delegations),
                Arc::strong_count(&go.stake_distribution),
                Arc::strong_count(pulser.free_vars.addrs_rew.as_ref().unwrap()),
            ]
        };
        let live = |ls: &LedgerState| {
            [
                Arc::strong_count(&ls.gov.governance),
                Arc::strong_count(&ls.certs.pool_params),
                Arc::strong_count(&ls.consensus.epoch_blocks_by_pool),
            ]
        };
        let (frozen_before, live_before) = (holders(&ls), live(&ls));
        let params = dugite_consensus::era_history::EraParams {
            epoch_size: 432_000,
            slot_length_ms: 1_000,
            safe_zone: 129_600,
            genesis_window: 129_600,
        };
        let eras = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
        let constants = QueryConstants::new(None, String::new(), 2, 1);
        let copy = ls.clone_for_queries();
        let state = constants.state_of(&copy, 0, &eras);
        drop(copy);
        assert!(state.possible_reward_update.0.computed.get().is_none());
        assert_eq!(holders(&ls), frozen_before.map(|n| n + 1), "shared");
        assert_eq!(live(&ls), live_before, "not held");

        let ask = |state: &NodeStateSnapshot| match handle_debug_new_epoch_state(state) {
            QueryResult::DebugNewEpochState {
                possible_reward_update,
                ..
            } => possible_reward_update,
            other => panic!("{other:?}"),
        };
        let first = ask(&state);
        let snap_go = &state.snap_go;
        let direct = build_possible_reward_update(&inputs(&ls), snap_go, 1);
        assert!(matches!(direct, PossibleRewardUpdateSnapshot::Pulsing(_)));
        assert_eq!(*first, direct);
        let of_another_holder = ask(&state.clone());
        assert!(Arc::ptr_eq(&first, &of_another_holder), "computed twice");
    }

    /// An empty Conway block at `slot`, chained to `prev`.
    fn empty_block(slot: u64, block_no: u64, prev: Hash32) -> dugite_primitives::block::Block {
        use dugite_primitives::block::{
            Block, BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput,
        };
        use dugite_primitives::time::{BlockNo, SlotNo};
        Block {
            header: BlockHeader {
                header_hash: Hash32::from_bytes([block_no as u8; 32]),
                prev_hash: prev,
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: HeaderProtocol::Praos,
                leios: None,
                block_number: BlockNo(block_no),
                slot: SlotNo(slot),
                epoch_nonce: Hash32::ZERO,
                body_size: 0,
                body_hash: Hash32::ZERO,
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion { major: 9, minor: 0 },
                kes_signature: vec![],
            },
            transactions: vec![],
            era: dugite_primitives::era::Era::Conway,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        }
    }

    /// The `nesRu` bytes `DebugNewEpochState` carries for `ls`: built by the query layer's
    /// own `LazyRewardUpdate` from the go snapshot the reply reports, and
    /// encoded by the reply's own `NewEpochState[4]` encoder.
    fn nes_ru_bytes(ls: &LedgerState) -> String {
        let snap_go = ls
            .epochs
            .snapshots
            .go
            .as_ref()
            .map(build_snapshot_stake_data)
            .unwrap_or_default();
        let ru = LazyRewardUpdate::of(ls, ls.security_param).get(&snap_go);
        let mut buf = Vec::new();
        crate::node::n2c_query::encoding::encode_possible_reward_update(
            &mut minicbor::Encoder::new(&mut buf),
            &ru,
        );
        hex::encode(buf)
    }

    /// #1610: after a rollback inside the reward-pulsing window, `DebugNewEpochState`'s
    /// `nesRu` is the `Pulsing` record the chain held at the rollback target, byte for byte,
    /// and stays equal block by block as the chain is re-applied. It was `SNothing` (`80`)
    /// from the rollback to the boundary: the ledger dropped the fold, and the query withheld
    /// the arm rather than report a fold restarted at its first credential.
    ///
    /// The rollback runs through `LedgerState::rollback_via_seq`, which the node's
    /// `handle_rollback_inner` calls for every rollback inside the volatile window.
    #[test]
    fn debug_new_epoch_state_nes_ru_survives_a_rollback_inside_the_pulsing_window() {
        use dugite_ledger::state::{BlockValidationMode, PoolRegistration, StakeSnapshot};
        use dugite_primitives::block::Point;
        use dugite_primitives::time::SlotNo;
        use std::collections::HashMap;

        let pool_id = Hash28::from_bytes([0x60; 28]);
        let creds: Vec<Hash32> = (0..3u8)
            .map(|i| {
                Credential::VerificationKey(Hash28::from_bytes([0x61 + i; 28])).to_typed_hash32()
            })
            .collect();
        let delegations: HashMap<Hash32, Hash28> = creds.iter().map(|c| (*c, pool_id)).collect();
        let mut reward_account = vec![0xe0u8];
        reward_account.extend_from_slice(&[0x70; 28]);
        let reg = PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::from_bytes([0xee; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 20,
            reward_account,
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        let go = StakeSnapshot {
            delegations: Arc::new(delegations),
            pool_stake: [(pool_id, Lovelace(3_000_000_000_000))]
                .into_iter()
                .collect(),
            pool_params: Arc::new([(pool_id, reg)].into_iter().collect()),
            stake_distribution: Arc::new(
                creds
                    .iter()
                    .map(|c| (*c, Lovelace(1_000_000_000_000)))
                    .collect(),
            ),
            ..StakeSnapshot::empty(EpochNo(0))
        };
        let params = ProtocolParameters::mainnet_defaults();
        let mut ls = LedgerState::new(params.clone());
        ls.epoch_length = 100;
        ls.shelley_transition_epoch = 0;
        ls.byron_epoch_length = 0;
        ls.randomness_stabilisation_window = 40; // window (40, 80]; pulse size 1
        ls.epochs.reserves = Lovelace(10_000_000_000_000_000);
        ls.epochs.snapshots.go = Some(go);
        ls.epochs.snapshots.bprev_blocks_by_pool =
            Arc::new([(pool_id, 10u64)].into_iter().collect());
        ls.epochs.prev_protocol_params = params;
        ls.epochs.prev_protocol_version_major = 11;
        for c in &creds {
            ls.certs.reward_accounts.insert(*c, Lovelace(0));
            ls.certs.stake_key_deposits.insert(*c, 2_000_000);
        }

        // 45 freezes the pulser; 50, 55, 60 pulse; 65 completes.
        let slots = [10u64, 45, 50, 55, 60, 65];
        let mut seq = None;
        let mut forward = Vec::new();
        let mut prev = Hash32::ZERO;
        for (i, slot) in slots.iter().enumerate() {
            let b = empty_block(*slot, i as u64 + 1, prev);
            prev = *b.hash();
            let d = ls
                .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
                .unwrap();
            match seq.as_mut() {
                None => {
                    seq = Some(dugite_ledger::ledger_seq::LedgerSeq::with_defaults(
                        ls.clone_without_utxos(),
                        1000,
                    ))
                }
                Some(seq) => seq.push(d),
            }
            forward.push((b, nes_ru_bytes(&ls)));
        }
        let mut seq = seq.unwrap();
        assert!(
            forward[3].1.starts_with("818300"),
            "control: SJust (Pulsing ..) at slot 55, got {}",
            &forward[3].1[..16.min(forward[3].1.len())]
        );
        assert!(
            forward[5].1.starts_with("818201"),
            "control: SJust (Complete ..) at slot 65"
        );

        let target = Point::Specific(SlotNo(55), *forward[3].0.hash());
        ls.rollback_via_seq(&mut seq, &target)
            .expect("the target is in the window");
        assert_eq!(
            nes_ru_bytes(&ls),
            forward[3].1,
            "nesRu right after the rollback"
        );
        for (b, want) in &forward[4..] {
            let d = ls
                .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
                .unwrap();
            seq.push(d);
            assert_eq!(&nes_ru_bytes(&ls), want, "slot {}", b.slot().0);
        }
    }

    /// #1610: the account deposit `DebugNewEpochState` (and `GetStakeDelegDeposits`) report
    /// is the one the ledger holds, never today's `ppKeyDeposit`. A registered account with
    /// no deposit entry is a state Haskell cannot represent (`casDeposit` is a field of every
    /// `ConwayAccountState`); it reads as the `0` the ledger counts for it in
    /// `utxosDeposited`, so the reply's accounts and its deposit pot agree.
    #[test]
    fn account_deposit_is_the_ledgers_never_the_current_key_deposit() {
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epochs.protocol_params.key_deposit = Lovelace(5_000_000);
        let paid = Credential::VerificationKey(Hash28::from_bytes([0x01; 28])).to_typed_hash32();
        let bare = Credential::VerificationKey(Hash28::from_bytes([0x02; 28])).to_typed_hash32();
        ls.certs.reward_accounts.insert(paid, Lovelace(0));
        ls.certs.reward_accounts.insert(bare, Lovelace(0));
        ls.certs.stake_key_deposits.insert(paid, 2_000_000);
        ls.certs.total_stake_key_deposits = 2_000_000;

        let detail = build_ledger_state_detail(&ls);
        let deposit_of = |hash: &Hash32| {
            detail
                .accounts
                .iter()
                .find(|a| a.credential_hash.as_slice() == &hash.as_ref()[..28])
                .map(|a| a.deposit)
        };
        assert_eq!(deposit_of(&paid), Some(2_000_000), "the deposit it paid");
        assert_eq!(deposit_of(&bare), Some(0), "the ledger holds none for it");
        assert_eq!(
            detail.accounts.iter().map(|a| a.deposit).sum::<u64>(),
            ls.certs.total_stake_key_deposits,
            "the accounts' deposits make up the stake-key part of utxosDeposited"
        );
        let rows = build_stake_deleg_deposits(&ls);
        let row = |hash: &Hash32| {
            rows.iter()
                .find(|r| r.credential_hash.as_slice() == &hash.as_ref()[..28])
                .map(|r| r.deposit)
        };
        assert_eq!((row(&paid), row(&bare)), (Some(2_000_000), Some(0)));
    }

    /// The `Complete` arm is built by `build_completed_reward_update` from the ledger's
    /// frozen snapshot. Whatever the encoder does, deltaF on the wire is `+feesSS`
    /// (`EncCBOR RewardUpdate` writes `invert df`, `deltaF = invert (toDeltaCoin feesSS)`),
    /// and `feesSS` is the snapshot's own frozen fee pot, not a live re-read.
    #[test]
    fn complete_reward_update_delta_f_is_plus_the_frozen_fee_pot_on_the_wire() {
        use crate::node::n2c_query::types::PossibleRewardUpdateSnapshot;
        use dugite_ledger::state::reward_pulser::PulsingRewUpdate;

        const FEES_SS: u64 = 28_399_205_434;
        let mut ls = pulsing_ledger();
        let Some(PulsingRewUpdate::Pulsing(mut snap)) = ls.epochs.rupd_snapshot.take() else {
            panic!("pulsing_ledger freezes a pulser");
        };
        // The frozen monetary step must agree with the boundary's own recomputation
        // (tau = 0.2): rPot = ssFee + deltaR1, deltaT1 = floor(tau * rPot), R = rPot - deltaT1.
        let delta_r1: u64 = 135_000_000_000_000;
        let r_pot = delta_r1 + FEES_SS;
        snap.fees = Lovelace(FEES_SS).into();
        snap.delta_r1 = Lovelace(delta_r1);
        snap.delta_t1 = Lovelace(r_pot / 5);
        snap.r = Lovelace(r_pot - r_pot / 5);
        ls.epochs.rupd_snapshot = Some(PulsingRewUpdate::Complete(snap));
        ls.epochs.snapshots.ss_fee = dugite_primitives::value::Pot::from(Lovelace(FEES_SS));

        let Some(PulsingRewUpdate::Complete(s)) = ls.epochs.rupd_snapshot.as_ref() else {
            unreachable!()
        };
        let complete = build_completed_reward_update(&inputs(&ls), s);
        // The same from the copy queries are answered from, which has no fold.
        assert!(ls.epochs.rupd_fold.fold.is_some());
        let of_the_copy = build_completed_reward_update(&inputs(&ls.clone_for_queries()), s);
        assert_eq!(format!("{of_the_copy:?}"), format!("{complete:?}"));
        let ru = PossibleRewardUpdateSnapshot::Complete(Box::new(complete));

        let mut buf = Vec::new();
        crate::node::n2c_query::encoding::encode_possible_reward_update(
            &mut minicbor::Encoder::new(&mut buf),
            &ru,
        );

        let mut dec = minicbor::Decoder::new(&buf);
        dec.array().unwrap(); // SJust
        dec.array().unwrap(); // sum
        assert_eq!(dec.u8().unwrap(), 1, "Complete");
        assert_eq!(dec.array().unwrap(), Some(5));
        dec.u64().unwrap(); // deltaT
        dec.i64().unwrap(); // deltaR
        dec.skip().unwrap(); // rs
        let at = dec.position();
        // deltaF: unsigned (major 0), 8-byte argument, value +feesSS.
        let mut want = vec![0x1b];
        want.extend_from_slice(&FEES_SS.to_be_bytes());
        assert_eq!(
            &buf[at..at + 9],
            want.as_slice(),
            "deltaF must be +feesSS: {:02x?}",
            &buf[at..at + 9]
        );
    }

    /// `build_ledger_state_detail` reads every field from the ledger rather than a
    /// constant: an account's balance, deposit, pool and DRep delegation, a pool's
    /// delegators and deposit, the VRF registry, the instant-stake index and the
    /// `UTxOState`/`VState` scalars.
    #[test]
    fn ledger_state_detail_is_read_from_the_ledger() {
        use dugite_primitives::transaction::DRep;
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let key_staker =
            Credential::VerificationKey(Hash28::from_bytes([0x01; 28])).to_typed_hash32();
        let script_staker = Credential::Script(Hash28::from_bytes([0x02; 28])).to_typed_hash32();
        let pool = Hash28::from_bytes([0x77; 28]);
        ls.certs.reward_accounts.insert(key_staker, Lovelace(9));
        ls.certs.reward_accounts.insert(script_staker, Lovelace(0));
        ls.certs.stake_key_deposits.insert(key_staker, 2_000_000);
        ls.certs.stake_key_deposits.insert(script_staker, 2_000_000);
        ls.certs.total_stake_key_deposits = 4_000_000;
        ls.certs.delegations.insert(key_staker, pool);
        ls.certs.pool_deposits.insert(pool, 500_000_000);
        ls.certs
            .vrf_key_hashes
            .insert(Hash32::from_bytes([0x66; 32]), 1);
        ls.certs
            .stake_distribution
            .stake_map
            .insert(key_staker, Lovelace(1_000));
        ls.certs
            .stake_distribution
            .stake_map
            .insert(script_staker, Lovelace(0));
        ls.utxo.epoch_fees = dugite_primitives::value::Pot(31);
        ls.utxo.pending_donations = dugite_primitives::value::Pot(5);
        {
            let gov = Arc::make_mut(&mut ls.gov.governance);
            gov.num_dormant_epochs = 3;
            gov.vote_delegations.insert(key_staker, DRep::NoConfidence);
        }

        let d = build_ledger_state_detail(&ls);
        assert_eq!(d.accounts.len(), 2);
        let key = d.accounts.iter().find(|a| a.credential_type == 0).unwrap();
        assert_eq!(key.credential_hash, [0x01; 28]);
        assert_eq!((key.balance, key.deposit), (9, 2_000_000));
        assert_eq!(key.pool, Some([0x77; 28]));
        assert_eq!(key.drep, Some((3, None)));
        let script = d.accounts.iter().find(|a| a.credential_type == 1).unwrap();
        assert_eq!(script.credential_hash, [0x02; 28]);
        assert_eq!((script.pool, script.drep), (None, None));
        assert_eq!(d.vrf_key_hashes, vec![(vec![0x66; 32], 1)]);
        // Zero stake is never in the instant-stake map.
        assert_eq!(d.instant_stake, [(0, [0x01; 28], 1_000)]);
        assert_eq!(d.deposited, 4_000_000 + 500_000_000);
        assert_eq!((d.fees, d.donation, d.num_dormant_epochs), (31, 5, 3));
    }

    /// The key forms the ledger writes split back into the wire `Credential`
    /// tag: `to_typed_hash32` for stake credentials, `DRep::credential_hash32`
    /// for the `psDRepDistr` keys `GetDRepStakeDistr` reads.
    #[test]
    fn typed_hash32_to_credential_reads_the_ledger_type_byte() {
        use dugite_primitives::transaction::DRep;
        let h = Hash28::from_bytes([0x42; 28]);
        assert_eq!(
            typed_hash32_to_credential(&Credential::Script(h).to_typed_hash32()),
            (1, [0x42; 28])
        );
        assert_eq!(
            typed_hash32_to_credential(&Credential::VerificationKey(h).to_typed_hash32()),
            (0, [0x42; 28])
        );
        assert_eq!(
            typed_hash32_to_credential(&DRep::ScriptHash(h).credential_hash32().unwrap()),
            (1, [0x42; 28])
        );
        assert_eq!(
            typed_hash32_to_credential(
                &DRep::KeyHash(h.to_hash32_padded())
                    .credential_hash32()
                    .unwrap()
            ),
            (0, [0x42; 28])
        );
    }

    #[test]
    fn query_drep_expiry_reports_stored_expiry_not_registration_epoch() {
        // Registered in epoch 1, then updated in epoch 2 with drep_activity=20
        // => stored expiry 22.  The old code answered 1 + 20 = 21.
        let drep = drep_with(1, 22);
        assert_eq!(
            query_drep_expiry(drep.drep_expiry.0, 0, EpochNo(3)),
            22,
            "UpdateDRep/vote must move the reported expiry"
        );
    }

    #[test]
    fn query_drep_expiry_adds_dormant_epochs_back() {
        // Haskell `queryDRepState` runs `updateDormantDRepExpiry` over a copy of
        // the VState, so quiet-governance epochs are refunded for reporting
        // even though the ledger has not refunded them yet.
        let drep = drep_with(1, 21);
        assert_eq!(query_drep_expiry(drep.drep_expiry.0, 1, EpochNo(3)), 22);
        assert_eq!(query_drep_expiry(drep.drep_expiry.0, 4, EpochNo(3)), 25);
    }

    #[test]
    fn query_drep_expiry_does_not_revive_an_already_expired_drep() {
        // Haskell: `if actualExpiry < currentEpoch then currentExpiry else actualExpiry`.
        // 5 + 2 = 7 < 20 => the refund is discarded, not applied.
        let drep = drep_with(1, 5);
        assert_eq!(query_drep_expiry(drep.drep_expiry.0, 2, EpochNo(20)), 5);
        // Boundary: `actual == current_epoch` is NOT "less than", so it applies.
        assert_eq!(query_drep_expiry(drep.drep_expiry.0, 2, EpochNo(7)), 7);
    }

    #[test]
    fn query_drep_expiry_is_defined_after_a_haskell_snapshot_import() {
        // A Mithril/Haskell-snapshot import cannot carry `registered_epoch` and
        // stores 0, but it does carry `drepExpiry` verbatim.  The old formula
        // answered `0 + drep_activity` for every DRep on such a database.
        let drep = drep_with(0, 431);
        assert_eq!(query_drep_expiry(drep.drep_expiry.0, 0, EpochNo(400)), 431);
    }

    #[test]
    fn query_drep_expiry_saturates_instead_of_overflowing() {
        let drep = drep_with(0, u64::MAX);
        assert_eq!(
            query_drep_expiry(drep.drep_expiry.0, 3, EpochNo(1)),
            u64::MAX
        );
    }

    // ─── credential_to_bytes ─────────────────────────────────────────────────
    //
    // Distinguishes key-hash (type=0) from script-hash (type=1) credentials in
    // the wire format used by GetGovState vote maps.  A flipped discriminator
    // would silently mis-categorize all script DReps in cardano-cli output.

    #[test]
    fn credential_to_bytes_discriminates_key_vs_script() {
        let key_hash = Hash28::from_bytes([0xAB; 28]);
        let cred = Credential::VerificationKey(key_hash);
        let (ty, bytes) = credential_to_bytes(&cred);
        assert_eq!(ty, 0);
        assert_eq!(bytes, vec![0xAB; 28]);

        let script_hash = Hash28::from_bytes([0xCD; 28]);
        let cred = Credential::Script(script_hash);
        let (ty, bytes) = credential_to_bytes(&cred);
        assert_eq!(ty, 1);
        assert_eq!(bytes, vec![0xCD; 28]);
    }

    // ─── gov_action_type_str ─────────────────────────────────────────────────
    //
    // String labels exposed via GetGovState — clients may match on these in
    // logs/dashboards, so the labels are part of our user-facing surface.

    #[test]
    fn gov_action_type_str_maps_each_variant() {
        let zero = Hash32::ZERO;
        // Construct one representative of each GovAction variant and pin its label.
        let cases: Vec<(GovAction, &str)> = vec![
            (
                GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::default(),
                    policy_hash: None,
                },
                "ParameterChange",
            ),
            (
                GovAction::HardForkInitiation {
                    prev_action_id: None,
                    protocol_version: (10, 0),
                },
                "HardForkInitiation",
            ),
            (
                GovAction::TreasuryWithdrawals {
                    withdrawals: Default::default(),
                    policy_hash: None,
                },
                "TreasuryWithdrawals",
            ),
            (
                GovAction::NoConfidence {
                    prev_action_id: None,
                },
                "NoConfidence",
            ),
            (
                GovAction::UpdateCommittee {
                    prev_action_id: None,
                    members_to_remove: Default::default(),
                    members_to_add: Default::default(),
                    threshold: Rational {
                        numerator: 2,
                        denominator: 3,
                    },
                },
                "UpdateCommittee",
            ),
            (
                GovAction::NewConstitution {
                    prev_action_id: None,
                    constitution: Constitution {
                        anchor: Anchor {
                            url: String::new(),
                            data_hash: zero,
                        },
                        script_hash: None,
                    },
                },
                "NewConstitution",
            ),
            (GovAction::InfoAction, "InfoAction"),
        ];
        for (action, expected) in cases {
            assert_eq!(gov_action_type_str(&action), expected, "{action:?}");
        }
    }

    // ─── build_vote_maps ─────────────────────────────────────────────────────
    //
    // build_vote_maps is the projection from the ledger's `votes_by_action`
    // map to the per-voter wire vectors consumed by GetGovState/GetRatifyState.
    // The function decides three things that are easy to get wrong:
    //  1. Voter type discrimination (CC vs DRep vs SPO)
    //  2. Vote-encoding (No=0, Yes=1, Abstain=2 — note the Yes/No swap)
    //  3. Hash truncation: SPO's StakePool(Hash32) is truncated to 28 bytes.
    // A single-action sentinel test catches silent breakage of any of those.

    #[test]
    fn build_vote_maps_classifies_voters_and_votes() {
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x11; 32]),
            action_index: 3,
        };

        let cc_cred = Credential::VerificationKey(Hash28::from_bytes([0xC0; 28]));
        let drep_cred = Credential::Script(Hash28::from_bytes([0xD1; 28]));
        // SPO uses bare Hash32 (not a Credential).  We seed all 32 bytes with a
        // distinguishable pattern so the truncation assertion is meaningful.
        let mut spo_bytes = [0u8; 32];
        spo_bytes[..28].copy_from_slice(&[0xE2; 28]);
        spo_bytes[28..].copy_from_slice(&[0xFF; 4]); // padding bytes that must be discarded
        let spo_id = Hash32::from_bytes(spo_bytes);

        let v_yes = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let v_no = VotingProcedure {
            vote: Vote::No,
            anchor: None,
        };
        let v_abstain = VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        };

        {
            let gov = Arc::make_mut(&mut ledger.gov.governance);
            gov.votes_by_action.insert(
                action_id.clone(),
                vec![
                    (Voter::ConstitutionalCommittee(cc_cred.clone()), v_yes),
                    (Voter::DRep(drep_cred.clone()), v_no),
                    (Voter::StakePool(spo_id), v_abstain),
                ]
                .into(),
            );
        }

        let (cc, drep, spo) = build_vote_maps(&ledger.gov.governance.votes_by_action, &action_id);

        assert_eq!(cc.len(), 1);
        assert_eq!(cc[0], (vec![0xC0; 28], 0u8, 1u8)); // VKey CC, Yes
        assert_eq!(drep.len(), 1);
        assert_eq!(drep[0], (vec![0xD1; 28], 1u8, 0u8)); // Script DRep, No
        assert_eq!(spo.len(), 1);
        // SPO hash is truncated to 28 bytes — the trailing 0xFF padding is
        // stripped, matching the Cardano wire format for StakePool key hashes.
        assert_eq!(spo[0], (vec![0xE2; 28], 2u8));
    }

    /// Regression test for issue #434.
    ///
    /// `votes_by_action`'s per-action votes are an `imbl::OrdMap<Voter, _>`
    /// (matching Haskell's `Map voter Vote`), so a re-vote by the same voter
    /// structurally overwrites the previous one (last-wins) — duplicates can no
    /// longer accumulate. Haskell's `proposalsAddVote` uses the same `Map.insert`
    /// semantics, and its CBOR decoder enforces no duplicate keys in the
    /// `gasDRepVotes` / `gasCommitteeVotes` / `gasStakePoolVotes` maps. Emitting
    /// duplicates on the wire causes cardano-cli to abort the whole `gov-state`
    /// response with `Final number of elements: <unique> does not match the
    /// total count that was decoded: <raw>`, surfacing as "0 active proposals".
    ///
    /// Building the map from a `Vec` with repeated voters must collapse them to
    /// the last observed vote (`OrdMap: From<Vec>` is last-wins), and
    /// `build_vote_maps` must then surface exactly one entry per voter.
    #[test]
    fn build_vote_maps_dedupes_repeat_voters_last_wins() {
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x55; 32]),
            action_index: 0,
        };
        let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0xAA; 28]));
        let cc_cred = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
        let mut spo_bytes = [0u8; 32];
        spo_bytes[..28].copy_from_slice(&[0xCC; 28]);
        let spo_id = Hash32::from_bytes(spo_bytes);
        let v_no = VotingProcedure {
            vote: Vote::No,
            anchor: None,
        };
        let v_yes = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let v_abstain = VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        };
        {
            let gov = Arc::make_mut(&mut ledger.gov.governance);
            gov.votes_by_action.insert(
                action_id.clone(),
                vec![
                    // Same DRep votes twice — second vote wins.
                    (Voter::DRep(drep_cred.clone()), v_no.clone()),
                    (Voter::DRep(drep_cred.clone()), v_yes.clone()),
                    // CC member votes three times — last wins.
                    (
                        Voter::ConstitutionalCommittee(cc_cred.clone()),
                        v_yes.clone(),
                    ),
                    (
                        Voter::ConstitutionalCommittee(cc_cred.clone()),
                        v_no.clone(),
                    ),
                    (
                        Voter::ConstitutionalCommittee(cc_cred.clone()),
                        v_abstain.clone(),
                    ),
                    // SPO votes twice — last wins.
                    (Voter::StakePool(spo_id), v_yes.clone()),
                    (Voter::StakePool(spo_id), v_no.clone()),
                ]
                .into(),
            );
        }
        let (cc, drep, spo) = build_vote_maps(&ledger.gov.governance.votes_by_action, &action_id);
        assert_eq!(drep.len(), 1, "drep duplicates must collapse to 1 entry");
        assert_eq!(drep[0], (vec![0xAA; 28], 0u8, 1u8), "last DRep vote=Yes");
        assert_eq!(cc.len(), 1, "cc duplicates must collapse to 1 entry");
        assert_eq!(cc[0], (vec![0xBB; 28], 0u8, 2u8), "last CC vote=Abstain");
        assert_eq!(spo.len(), 1, "spo duplicates must collapse to 1 entry");
        assert_eq!(spo[0], (vec![0xCC; 28], 0u8), "last SPO vote=No");
    }

    #[test]
    fn build_vote_maps_returns_empty_for_unknown_action() {
        // Sanity guard: an action id with no recorded votes must produce
        // empty vectors rather than panicking on the lookup.
        let ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let unknown = GovActionId {
            transaction_id: Hash32::from_bytes([0x99; 32]),
            action_index: 0,
        };
        let (cc, drep, spo) = build_vote_maps(&ledger.gov.governance.votes_by_action, &unknown);
        assert!(cc.is_empty());
        assert!(drep.is_empty());
        assert!(spo.is_empty());
    }

    // ─── build_proposal_snapshot_list (#922) ─────────────────────────────────
    //
    // `build_proposal_snapshot_list` is shared by the LIVE proposal view
    // (`GetGovState`, tag 24 — reads `ls.gov.governance.proposals` directly)
    // and the FROZEN DRep-pulser view (`GetProposals`, tag 31 — reads
    // `PulsingSnapshot::proposals`, refreshed only at epoch boundaries).
    // These tests exercise the function directly against synthetic
    // live/frozen maps to prove: (a) a mid-epoch submission present in the
    // live map is simply absent from a frozen map that predates it, and (b)
    // submission order (not `GovActionId`/hash order) is preserved even after
    // a proposal is removed (e.g. by enactment or expiry).

    fn info_action_proposal(
        submission_index: u64,
        proposed_epoch: u64,
    ) -> dugite_ledger::state::ProposalState {
        dugite_ledger::state::ProposalState {
            procedure: dugite_primitives::transaction::ProposalProcedure {
                deposit: Lovelace(100_000_000_000),
                return_addr: vec![0u8; 29],
                gov_action: GovAction::InfoAction,
                anchor: Anchor {
                    url: "https://example.com/p".to_string(),
                    data_hash: Hash32::from_bytes([0xAA; 32]),
                },
            },
            proposed_epoch: EpochNo(proposed_epoch),
            expires_epoch: EpochNo(proposed_epoch + 6),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index,
        }
    }

    /// #922 core mechanism: a proposal present in the LIVE map but not yet
    /// folded into the FROZEN (pulser) map must not appear when
    /// `build_proposal_snapshot_list` is run against the frozen map — this is
    /// exactly what distinguishes `GetProposals` (frozen) from `GetGovState`
    /// (live) at the same tip.
    #[test]
    fn build_proposal_snapshot_list_mid_epoch_submission_invisible_in_frozen_map() {
        let empty_votes: imbl::OrdMap<GovActionId, imbl::OrdMap<Voter, VotingProcedure>> =
            imbl::OrdMap::new();

        let id_a = GovActionId {
            transaction_id: Hash32::from_bytes([0x01; 32]),
            action_index: 0,
        };
        let id_b_mid_epoch = GovActionId {
            transaction_id: Hash32::from_bytes([0x02; 32]),
            action_index: 0,
        };

        // Frozen (pulser) map as captured at the LAST epoch boundary: only
        // proposal A existed then.
        let mut frozen_proposals = imbl::OrdMap::new();
        frozen_proposals.insert(id_a.clone(), info_action_proposal(0, 100));
        let frozen =
            build_proposal_snapshot_list(&frozen_proposals, &empty_votes, None, None, None, None);
        assert_eq!(frozen.len(), 1);
        assert_eq!(frozen[0].tx_id, vec![0x01u8; 32]);

        // Live map: proposal B was submitted mid-epoch, after the pulser
        // snapshot was taken but before the next boundary.
        let mut live_proposals = frozen_proposals.clone();
        live_proposals.insert(id_b_mid_epoch.clone(), info_action_proposal(1, 100));
        let live =
            build_proposal_snapshot_list(&live_proposals, &empty_votes, None, None, None, None);
        assert_eq!(
            live.len(),
            2,
            "the live view (GetGovState) must see the mid-epoch submission immediately"
        );
        assert!(
            !frozen.iter().any(|p| p.tx_id == vec![0x02u8; 32]),
            "the frozen view (GetProposals) must NOT see it before the next epoch boundary"
        );

        // Simulate the epoch-boundary pulser refresh: the new frozen map is
        // rebuilt from what is now live, so the deferred proposal appears.
        let refreshed =
            build_proposal_snapshot_list(&live_proposals, &empty_votes, None, None, None, None);
        assert_eq!(
            refreshed.len(),
            2,
            "after the epoch boundary rotates the pulser, the deferred proposal must appear"
        );
    }

    /// Submission order — not `GovActionId` (hash) order — must be preserved,
    /// including after a proposal is removed from the map (e.g. by
    /// enactment/expiry at a prior boundary). This guards the #906 ordering
    /// fix for both the live and frozen call sites sharing this function.
    #[test]
    fn build_proposal_snapshot_list_preserves_submission_order_after_removal() {
        let empty_votes: imbl::OrdMap<GovActionId, imbl::OrdMap<Voter, VotingProcedure>> =
            imbl::OrdMap::new();

        // Three proposals submitted in order C, A, B (deliberately NOT hash
        // order: 0xCC > 0xAA in byte order, so a hash-order sort would put A
        // first).
        let id_c = GovActionId {
            transaction_id: Hash32::from_bytes([0xCC; 32]),
            action_index: 0,
        };
        let id_a = GovActionId {
            transaction_id: Hash32::from_bytes([0xAA; 32]),
            action_index: 0,
        };
        let id_b = GovActionId {
            transaction_id: Hash32::from_bytes([0xBB; 32]),
            action_index: 0,
        };

        let mut proposals = imbl::OrdMap::new();
        proposals.insert(id_c.clone(), info_action_proposal(0, 100));
        proposals.insert(id_a.clone(), info_action_proposal(1, 100));
        proposals.insert(id_b.clone(), info_action_proposal(2, 100));

        let result = build_proposal_snapshot_list(&proposals, &empty_votes, None, None, None, None);
        assert_eq!(
            result.iter().map(|p| p.tx_id[0]).collect::<Vec<_>>(),
            vec![0xCC, 0xAA, 0xBB],
            "submission order must survive even though it's not hash order"
        );

        // Now remove the middle-submitted proposal (A) — as ratification
        // would after enactment/expiry — and confirm C, B keep their
        // relative submission order (no reordering/compaction artifacts).
        proposals.remove(&id_a);
        let after_removal =
            build_proposal_snapshot_list(&proposals, &empty_votes, None, None, None, None);
        assert_eq!(
            after_removal.iter().map(|p| p.tx_id[0]).collect::<Vec<_>>(),
            vec![0xCC, 0xBB]
        );
    }

    // ─── zero-stake delegators in the snapshot answers ──────────────────────
    //
    // `StakePoolSnapShot` is built from the pool's UNFILTERED delegator set
    // (cardano-ledger rev 95b369053fd3, `State/SnapShots.hs` L241
    // `spssNumDelegators = Set.size spsDelegators`, L256-257
    // `selfDelegatedOwners`), and `calculatePoolDistr'` keeps a pool when
    // `spssNumDelegators > 0` (L650-660). The ActiveStake half
    // (`snap.delegations`) holds only credentials with stake, so these answers
    // must read the stored delegator facts, not count `delegations`.

    /// A snapshot as SNAP stores it: pool Q's only delegator (also its owner)
    /// holds nothing, so it is in neither `delegations` nor
    /// `stake_distribution`, but Q still has one delegator and a zero entry.
    fn zero_stake_delegator_snapshot() -> (dugite_ledger::state::StakeSnapshot, Hash28, Hash28) {
        use dugite_ledger::state::{PoolRegistration, StakeSnapshot};
        let pool_p = Hash28::from_bytes([0x91; 28]);
        let pool_q = Hash28::from_bytes([0x92; 28]);
        let q_owner = Hash28::from_bytes([0xA3; 28]);
        let funded = Hash32::from_bytes([0xA1; 32]);
        let reg = |pool_id: Hash28, owner: Hash28| PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::from_bytes([pool_id.as_ref()[0]; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![0xe0; 29],
            owners: vec![owner],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        let mut snap = StakeSnapshot::empty(EpochNo(1));
        snap.delegations = Arc::new([(funded, pool_p)].into_iter().collect());
        snap.stake_distribution = Arc::new([(funded, Lovelace(5_000_000))].into_iter().collect());
        snap.pool_stake = [(pool_p, Lovelace(5_000_000)), (pool_q, Lovelace(0))]
            .into_iter()
            .collect();
        snap.pool_params = Arc::new(
            [
                (pool_p, reg(pool_p, pool_p)),
                (pool_q, reg(pool_q, q_owner)),
            ]
            .into_iter()
            .collect(),
        );
        snap.pool_num_delegators = [(pool_p, 1), (pool_q, 1)].into_iter().collect();
        snap.pool_self_delegated_owners = [(pool_q, vec![q_owner])].into_iter().collect();
        (snap, pool_p, pool_q)
    }

    #[test]
    fn pool_distr_keeps_a_pool_whose_only_delegator_holds_no_stake() {
        let (snap, pool_p, pool_q) = zero_stake_delegator_snapshot();
        let (entries, total) = build_pool_distr(&snap, false);
        assert_eq!(total, 5_000_000);
        let q = entries
            .iter()
            .find(|e| e.pool_id == pool_q.as_ref())
            .expect("Q is in PoolDistr");
        assert_eq!((q.stake, q.delegator_count), (0, 1));
        let p = entries
            .iter()
            .find(|e| e.pool_id == pool_p.as_ref())
            .unwrap();
        assert_eq!((p.stake, p.delegator_count), (5_000_000, 1));
    }

    /// Haskell's `calculatePoolDistr'` walks `ssStakePoolsSnapShot`, which holds only
    /// registered pools; `pdTotalActiveStake` still counts the stake.
    #[test]
    fn pool_distr_leaves_out_an_unregistered_pool_and_keeps_its_stake_in_the_total() {
        let (mut snap, pool_p, pool_q) = zero_stake_delegator_snapshot();
        let dangling = Hash28::from_bytes([0x93; 28]);
        snap.pool_stake.insert(dangling, Lovelace(1_000_000));
        let (entries, total) = build_pool_distr(&snap, false);
        let ids: Vec<&[u8]> = entries.iter().map(|e| e.pool_id.as_slice()).collect();
        assert_eq!(ids, vec![pool_p.as_ref(), pool_q.as_ref()]);
        assert_eq!(total, 6_000_000);
    }

    #[test]
    fn snapshot_stake_data_reports_unfiltered_delegator_facts() {
        let (snap, _, pool_q) = zero_stake_delegator_snapshot();
        let data = build_snapshot_stake_data(&snap);
        let q = data
            .pool_entries
            .iter()
            .find(|e| e.pool_id == pool_q.as_ref())
            .expect("Q has a pool snapshot entry");
        assert_eq!(
            q.num_delegators, 1,
            "numDelegators counts the zero-stake one"
        );
        assert_eq!(
            q.self_delegated_owners,
            vec![vec![0xA3u8; 28]],
            "a zero-stake self-delegated owner is kept"
        );
        assert_eq!(q.self_delegated_owners_stake, 0);
        // The ActiveStake half still holds only the credential with stake.
        assert_eq!(data.stake_entries.len(), 1);
    }

    /// The startup `recompute_snapshot_pool_stakes` rebuilds `pool_stake` from the
    /// non-zero `delegations`; Q (stake 0, one delegator) must still be in
    /// PoolDistr afterwards, as on a node that never restarted.
    #[test]
    fn pool_distr_keeps_the_zero_stake_pool_after_the_startup_recompute() {
        let (snap, _, pool_q) = zero_stake_delegator_snapshot();
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epochs.snapshots.set = Some(snap);
        ls.recompute_snapshot_pool_stakes();
        let (entries, _) = build_pool_distr(ls.epochs.snapshots.set.as_ref().unwrap(), false);
        let q = entries
            .iter()
            .find(|e| e.pool_id == pool_q.as_ref())
            .expect("Q is still in PoolDistr after the recompute");
        assert_eq!((q.stake, q.delegator_count), (0, 1));
    }

    /// `GetStakeDistribution2` from the live ledger to the bytes of the reply.
    /// `calculatePoolDistr'` (cardano-ledger 8af7a3a915, `State/SnapShots.hs` L650-660)
    /// guards on `spssNumDelegators > 0`: Q, whose only delegator holds nothing, is in
    /// it at 0/1, R without a delegator is not.
    #[test]
    fn stake_distribution_keeps_a_pool_whose_only_delegator_holds_no_stake() {
        use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
        use crate::node::n2c_query::QueryResult;

        let (snap, pool_p, pool_q) = zero_stake_delegator_snapshot();
        let pool_r = Hash28::from_bytes([0x94; 28]);
        let mut pools = (*snap.pool_params).clone();
        let mut r = pools[&pool_p].clone();
        r.pool_id = pool_r;
        pools.insert(pool_r, r);

        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.certs.pool_params = Arc::new(pools);
        // P's delegator has all of its stake in its reward account, Q's an empty one.
        for (byte, pool, reward) in [(0xA1, pool_p, 5_000_000), (0xA3, pool_q, 0)] {
            let account = Hash32::from_bytes([byte; 32]);
            ls.certs.delegations.insert(account, pool);
            ls.certs.reward_accounts.insert(account, Lovelace(reward));
        }
        ls.max_lovelace_supply = 50_000_000;
        ls.epochs.reserves = Lovelace(30_000_000);

        let (pools, total_active_stake) = build_live_stake_pools(&ls);
        let reply = encode_query_result(&QueryResult::StakeDistribution2 {
            pools,
            total_active_stake,
        });
        let inner = strip_wrappers_for_test(&reply);
        let mut dec = minicbor::Decoder::new(&inner);
        assert_eq!(dec.array().unwrap(), Some(2));
        let n = dec.map().unwrap().expect("definite length");
        let mut entries = Vec::new();
        for _ in 0..n {
            let id = dec.bytes().unwrap().to_vec();
            assert_eq!(dec.array().unwrap(), Some(3));
            dec.tag().unwrap();
            assert_eq!(dec.array().unwrap(), Some(2));
            let share = (dec.u64().unwrap(), dec.u64().unwrap());
            let stake = dec.u64().unwrap();
            dec.bytes().unwrap(); // VRF key hash
            entries.push((id, share, stake));
        }
        assert_eq!(
            entries,
            vec![
                (pool_p.as_ref().to_vec(), (1, 4), 5_000_000),
                (pool_q.as_ref().to_vec(), (0, 1), 0),
            ]
        );
        assert_eq!(dec.u64().unwrap(), 5_000_000, "pdTotalActiveStake");
    }

    /// What a certified endorser block with invalid transactions may leave behind: an account
    /// that Q lists and that delegates to none, and one that delegates to Q and is not listed.
    /// `mkStakePoolSnapShot` (cardano-ledger 12.0.1, `State/SnapShots.hs` L214-261) goes by the
    /// lists, `sumAllActiveStake` by the accounts, and `utxosDeposited` by the transactions.
    #[test]
    fn pools_have_the_delegators_that_they_list() {
        let (snap, pool_p, pool_q) = zero_stake_delegator_snapshot();
        let account = |byte| Hash32::from_bytes([byte; 32]);
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.certs.pool_params = snap.pool_params.clone();
        for (byte, pool, stake) in [
            (0xA1, Some(pool_p), 10),
            (0xA3, None, 100),
            (0xA5, Some(pool_q), 7),
        ] {
            let rewards = &mut ls.certs.reward_accounts;
            rewards.insert(account(byte), Lovelace(stake));
            if let Some(pool) = pool {
                ls.certs.delegations.insert(account(byte), pool);
            }
        }
        let usual = build_ledger_state_detail(&ls).deposited;
        let unusual = &mut ls.certs.unusual;
        unusual.listed.insert((pool_q, account(0xA3)));
        unusual.not_listed.insert((pool_q, account(0xA5)));
        unusual.deposits = -5;

        let (pools, total) = build_live_stake_pools(&ls);
        let mut pools: Vec<_> = pools
            .iter()
            .map(|p| (p.pool_id.as_slice(), p.stake, p.delegator_count))
            .collect();
        pools.sort();
        assert_eq!(pools, [(pool_p.as_ref(), 10, 1), (pool_q.as_ref(), 0, 1)]);
        assert_eq!(total, 17);

        let detail = build_ledger_state_detail(&ls);
        let of_q = detail
            .stake_pools
            .iter()
            .find(|p| p.params.pool_id == pool_q.as_ref());
        let listed = typed_hash32_to_credential(&account(0xA3));
        assert_eq!(of_q.unwrap().delegators, [listed]);
        assert_eq!(detail.deposited, usual - 5);
    }

    /// The bytes of the reply to `GetStakeDistribution2` for a ledger with the pools P, Q
    /// and R, whose accounts are `(account, pool, UTxO stake, rewards)`. The `set` snapshot
    /// has other stake than the live accounts: 5,000,000 in P.
    fn stake_distribution_reply(accounts: &[(u8, Hash28, u64, u64)]) -> String {
        use crate::node::n2c_query::encoding::encode_query_result;
        use crate::node::n2c_query::stake::handle_stake_distribution2;

        let (snap, pool_p, _) = zero_stake_delegator_snapshot();
        let pool_r = Hash28::from_bytes([0x94; 28]);
        let mut pools = (*snap.pool_params).clone();
        let mut r = pools[&pool_p].clone();
        r.pool_id = pool_r;
        pools.insert(pool_r, r);

        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.certs.pool_params = Arc::new(pools);
        ls.epochs.snapshots.set = Some(snap);
        for (byte, pool, utxo, rewards) in accounts {
            let account = Hash32::from_bytes([*byte; 32]);
            ls.certs.delegations.insert(account, *pool);
            ls.certs.reward_accounts.insert(account, Lovelace(*rewards));
            let stake = &mut ls.certs.stake_distribution.stake_map;
            stake.insert(account, Lovelace(*utxo));
        }
        // 24,000,000 lovelace in circulation.
        ls.epochs.reserves = Lovelace(45_000_000_000_000_000 - 24_000_000);

        let params = dugite_consensus::era_history::EraParams {
            epoch_size: 432_000,
            slot_length_ms: 1_000,
            safe_zone: 129_600,
            genesis_window: 129_600,
        };
        let eras = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
        let constants = QueryConstants::new(None, String::new(), 2, 1);
        let state = constants.state_of(&ls, 0, &eras);
        hex::encode(encode_query_result(&handle_stake_distribution2(&state)))
    }

    /// `pdTotalActiveStake` of `GetStakeDistribution2` is the live stake, not that of the
    /// `set` snapshot: `poolsByTotalStakeFraction` takes it from `currentSnapshot`
    /// (cardano-ledger 8af7a3a915, `Shelley/API/Wallet.hs` L185-202, L261-268). It counts
    /// the 3,000,000 delegated to a pool that is not registered (`sumAllActiveStake`,
    /// `State/Stake.hs`). Neither node reaches such a state, as DELEG refuses the delegation
    /// and POOLREAP clears it; it is here to pin the formula.
    /// The bytes are written from the Haskell encoders, not by dugite.
    #[test]
    fn stake_distribution_total_is_the_live_stake_not_the_set_snapshots() {
        let pool = |byte| Hash28::from_bytes([byte; 28]);
        let reply = stake_distribution_reply(&[
            (0xA1, pool(0x91), 4_000_000, 2_000_000),
            (0xA3, pool(0x92), 0, 0),
            (0xA5, pool(0x95), 3_000_000, 0),
        ]);
        assert_eq!(
            reply,
            "82048182a2581c9191919191919191919191919191919191919191919191919191919183d81e\
             8201041a005b8d80582091919191919191919191919191919191919191919191919191919191\
             91919191581c9292929292929292929292929292929292929292929292929292929283d81e82\
             000100582092929292929292929292929292929292929292929292929292929292929292921a\
             00895440"
        );
    }

    /// `sumAllActiveStake` is a `NonZero Coin`, 1 where nobody holds anything. The pool with
    /// a delegator is still in the map.
    #[test]
    fn stake_distribution_total_is_one_when_no_delegator_holds_stake() {
        let reply = stake_distribution_reply(&[(0xA3, Hash28::from_bytes([0x92; 28]), 0, 0)]);
        assert_eq!(
            reply,
            "82048182a1581c9292929292929292929292929292929292929292929292929292929283d81e\
             8200010058209292929292929292929292929292929292929292929292929292929292929292\
             01"
        );
    }

    // ─── GetInterpreter: the final era is bounded by its safe zone ──────────────

    fn final_era(start_slot: u64, start_epoch: u64) -> Vec<crate::node::n2c_query::EraSummary> {
        vec![crate::node::n2c_query::EraSummary {
            start_next_peras_round: 0,
            peras_round_length: None,
            start_slot,
            start_epoch,
            start_time_pico: u128::from(start_slot) * 1_000_000_000_000,
            end: None,
            epoch_size: 86_400,
            slot_length_ms: 1_000,
            safe_zone: 25_920,
            genesis_window: 25_920,
        }]
    }

    /// cardano-node 11.0.1 on preview from origin (captured with cardano-cli 11.0.0.0
    /// `query era-history`): Conway starts at `[0, 0, 0]` and ends at `[86400 s, slot 86400,
    /// epoch 1]` with `StandardSafeZone 25920`.
    #[test]
    fn the_final_era_ends_at_the_first_epoch_boundary_past_the_safe_zone() {
        let h = with_final_era_horizon(final_era(0, 0), None);
        let end = h[0].end.as_ref().expect("bounded");
        assert_eq!((end.slot, end.epoch), (86_400, 1));
        assert_eq!(end.time_pico, 86_400_000_000_000_000);
        assert_eq!(end.time_pico, 0x0132_f457_9c98_0000);
    }

    /// `max (next tip) start + safeFromTip`, rounded UP to an epoch boundary; an exact boundary
    /// stays (`inEpoch == 0`), one slot over goes to the next epoch.
    #[test]
    fn the_horizon_follows_the_ledger_tip() {
        let end = |tip: u64| {
            with_final_era_horizon(final_era(0, 0), Some(tip))[0]
                .end
                .clone()
                .unwrap()
        };
        // next tip 100,001 + 25,920 = 125,921: epoch 2 starts at 172,800.
        assert_eq!((end(100_000).slot, end(100_000).epoch), (172_800, 2));
        // next tip 60,480 + 25,920 = 86,400 exactly: epoch 1.
        assert_eq!((end(60_479).slot, end(60_479).epoch), (86_400, 1));
        // One slot later it is 86,401: epoch 2.
        assert_eq!((end(60_480).slot, end(60_480).epoch), (172_800, 2));
    }

    /// An era that starts after the tip is bounded from its own start (`max .. (boundSlot lo)`),
    /// and an era that already has an end is left alone.
    #[test]
    fn the_horizon_counts_from_the_era_start_when_the_tip_is_earlier() {
        let h = with_final_era_horizon(final_era(172_800, 2), Some(10));
        let end = h[0].end.as_ref().unwrap();
        assert_eq!((end.slot, end.epoch), (172_800 + 86_400, 3));
        let again = with_final_era_horizon(h.clone(), Some(10_000_000));
        assert_eq!(again[0].end.as_ref().unwrap().slot, end.slot);
    }

    /// `TransitionKnown`: a preview-shaped Conway era (epoch 86,400 slots, safe zone 25,920)
    /// that starts at epoch 2 and forks at epoch 5 ends at slot `172,800 + 3 * 86,400 =
    /// 432,000`, epoch 5, and the next era starts there and is bounded by its own safe zone
    /// from its start: one epoch later. Hand-derived from `reconstructSummary`.
    #[test]
    fn a_known_transition_splits_the_final_era_at_the_fork_epoch() {
        let h = with_known_transition(final_era(172_800, 2), 5, Some(200_000), Some(90));
        assert_eq!(h.len(), 2);
        let end = h[0].end.as_ref().expect("the current era ends at the fork");
        assert_eq!((end.slot, end.epoch), (432_000, 5));
        assert_eq!(end.time_pico, 432_000 * 1_000_000_000_000);
        assert_eq!(
            (h[1].start_slot, h[1].start_epoch, h[1].start_time_pico),
            (432_000, 5, end.time_pico)
        );
        let next_end = h[1].end.as_ref().expect("bounded by its own safe zone");
        assert_eq!((next_end.slot, next_end.epoch), (432_000 + 86_400, 6));
        // Peras: Conway has none, so its end bound keeps round 0; the next era has round length
        // 90 and advances by `inEraSlots div 90` = 86,400 / 90 = 960 (`mkUpperBound`).
        assert_eq!((end.next_peras_round, h[0].peras_round_length), (0, None));
        assert_eq!(
            (h[1].start_next_peras_round, h[1].peras_round_length),
            (0, Some(90))
        );
        assert_eq!(next_end.next_peras_round, 960);
        // The unknown-transition bound would have been the tip's horizon, epoch 3.
        let unknown = with_final_era_horizon(final_era(172_800, 2), Some(200_000));
        assert_eq!(unknown[0].end.as_ref().unwrap().epoch, 3);
        // A fork epoch at or before the era's start is not a split.
        assert_eq!(
            with_known_transition(final_era(172_800, 2), 2, None, Some(90)).len(),
            1
        );
    }

    /// An `EraHistory` that already holds a Dijkstra entry: its summary has Peras enabled
    /// (round length 90, so a 5-element `EraParams`), Conway before it does not, and the
    /// horizon's `boundNextPerasRound` advances by `inEraSlots div 90` from the round Conway
    /// left (`mkUpperBound`, Summary.hs L139-146).
    #[test]
    fn a_dijkstra_entry_in_the_era_history_has_peras_enabled() {
        use dugite_consensus::era_history::{EraHistory, EraParams};
        use dugite_primitives::era::Era;
        let params = EraParams {
            epoch_size: 1_000,
            slot_length_ms: 1_000,
            safe_zone: 1_500,
            genesis_window: 1_500,
        };
        let mut eh = EraHistory::from_genesis(params.clone(), params, 0);
        eh.record_era_transition(Era::Conway, 2).unwrap();
        eh.record_era_transition(Era::Dijkstra, 5).unwrap();

        let summaries = era_history_summaries(&eh);
        let (conway, dijkstra) = (
            &summaries[summaries.len() - 2],
            &summaries[summaries.len() - 1],
        );
        assert_eq!(conway.peras_round_length, None, "Conway has no Peras");
        let conway_end = conway.end.as_ref().expect("Conway is closed");
        assert_eq!((conway_end.epoch, conway_end.next_peras_round), (5, 0));
        assert_eq!(dijkstra.peras_round_length, Some(90));
        assert_eq!(
            (dijkstra.start_epoch, dijkstra.start_next_peras_round),
            (5, 0)
        );

        // Horizon: 1,500 safe-zone slots from the era start round up to 2 epochs, 2,000 slots,
        // so the end is epoch 7 and `boundNextPerasRound` is 2,000 div 90 = 22.
        let with_horizon = with_final_era_horizon(summaries, None);
        let end = with_horizon.last().unwrap().end.as_ref().expect("bounded");
        assert_eq!((end.epoch, end.next_peras_round), (7, 22));

        // On the wire: array(5) ending in the round length, the end bound's last field 22.
        use crate::node::n2c_query::encoding::encode_query_result;
        use crate::node::n2c_query::QueryResult;
        let bytes = encode_query_result(&QueryResult::EraHistory(with_horizon));
        let mut dec = minicbor::Decoder::new(&bytes);
        dec.array().unwrap();
        dec.u32().unwrap();
        assert_eq!(dec.array().unwrap(), None);
        let mut last = None;
        while dec.datatype().unwrap() != minicbor::data::Type::Break {
            let start = dec.position();
            dec.skip().unwrap();
            last = Some(start..dec.position());
        }
        let tail = &bytes[last.unwrap()];
        let mut d = minicbor::Decoder::new(tail);
        assert_eq!(d.array().unwrap(), Some(3));
        d.skip().unwrap(); // start bound
        assert_eq!(d.array().unwrap(), Some(4));
        d.skip().unwrap();
        d.skip().unwrap();
        assert_eq!(d.u64().unwrap(), 7);
        assert_eq!(d.u64().unwrap(), 22, "end bound's boundNextPerasRound");
        assert_eq!(d.array().unwrap(), Some(5), "Dijkstra EraParams");
        assert_eq!((d.u64().unwrap(), d.u64().unwrap()), (1_000, 1_000));
        d.skip().unwrap(); // safe zone
        assert_eq!(d.u64().unwrap(), 1_500);
        assert_eq!(d.u64().unwrap(), 90);
    }
}
