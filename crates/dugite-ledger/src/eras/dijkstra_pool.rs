//! The stake pools of the Dijkstra era: which keys are in use, and what POOL, POOLREAP and
//! POOLUPDATE do with them.
//!
//! cardano-ledger 12.0.1, `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Rules/{Pool,PoolReap,
//! PoolUpdate}.hs`. `Dijkstra/Rules/Pool.hs` L180-198 has the invariants:
//!
//! - `psVRFKeyHashes` counts, for each VRF key hash, the active pools with it and the pools whose
//!   future parameters have it while the active ones have another.
//! - `psBlsKeyHashes` holds the hash of every BLS public key in active or future parameters.
//!
//! Conway's bookkeeping of the VRF keys is another one (`common::apply_shared_certs` and
//! `conway::process_epoch_transition`) and does not keep the first of these. The fork counts
//! anew.

use std::collections::HashMap;
use std::sync::Arc;

use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::PoolParams;

use crate::state::substates::{CertSubState, EpochSubState, GovSubState};
use crate::state::{PoolRegistration, RegisteredBlsKey};

/// The keys of one set of pool parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnKeys {
    pub vrf: Hash32,
    /// The hash of the BLS public key.
    pub bls: Option<Hash32>,
}

impl OwnKeys {
    pub fn of(pool: &PoolRegistration) -> Self {
        OwnKeys {
            vrf: pool.vrf_keyhash,
            bls: pool.bls_key.as_ref().map(RegisteredBlsKey::key_hash),
        }
    }

    pub fn of_certificate(params: &PoolParams) -> Self {
        let hash = |key: &dugite_primitives::transaction::PoolBlsKey| {
            dugite_crypto::leios::hash_public_key(&key.public_key)
        };
        OwnKeys {
            vrf: params.vrf_keyhash,
            bls: params.bls_key.as_ref().map(hash),
        }
    }
}

/// What a registered pool holds: the keys of its active parameters, and of its future ones when
/// it has any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub active: OwnKeys,
    pub future: Option<OwnKeys>,
}

impl Held {
    /// What a pool that had `before` holds after registering `new`.
    pub fn after_registration(before: Option<Held>, new: OwnKeys) -> Self {
        match before {
            None => Held {
                active: new,
                future: None,
            },
            Some(held) => Held {
                future: Some(new),
                ..held
            },
        }
    }
}

/// Which keys of a registration another pool uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Clash {
    /// `VRFKeyHashAlreadyRegistered`
    pub vrf: bool,
    /// `BlsKeyAlreadyRegistered`
    pub bls: bool,
}

/// `psVRFKeyHashes` and `psBlsKeyHashes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeysInUse {
    pub vrf: imbl::HashMap<Hash32, u64>,
    pub bls: imbl::HashSet<Hash32>,
}

impl KeysInUse {
    /// Counted from the pools: `populateBlsKeyHashes . populateVRFKeyHashes`
    /// (cardano-ledger-core 12.0.1 `State/CertState.hs`).
    pub fn recount<'a>(
        active: &HashMap<Hash28, PoolRegistration>,
        future: impl IntoIterator<Item = (&'a Hash28, &'a PoolRegistration)>,
    ) -> Self {
        let mut keys = KeysInUse::default();
        for pool in active.values() {
            let own = OwnKeys::of(pool);
            keys.hold_vrf(own.vrf);
            keys.bls.extend(own.bls);
        }
        for (id, pool) in future {
            let own = OwnKeys::of(pool);
            if active.get(id).map(|a| a.vrf_keyhash) != Some(own.vrf) {
                keys.hold_vrf(own.vrf);
            }
            keys.bls.extend(own.bls);
        }
        keys
    }

    /// `addVRFKeyHashOccurrence`
    fn hold_vrf(&mut self, key: Hash32) {
        let count = self.vrf.entry(key).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// `removeVRFKeyHashOccurrence`
    fn release_vrf(&mut self, key: &Hash32) {
        match self.vrf.get(key).copied() {
            Some(count) if count > 1 => {
                self.vrf.insert(*key, count - 1);
            }
            _ => {
                self.vrf.remove(key);
            }
        }
    }

    /// Whether another pool uses a key of a registration, `held` being what the pool that
    /// registers has now: `None` for a new pool (`Pool.hs` L264-267, L292-297, L322).
    pub fn clash(&self, held: Option<&Held>, new: &OwnKeys) -> Clash {
        let own_vrf = held.is_some_and(|h| {
            new.vrf == h.active.vrf || h.future.is_some_and(|future| future.vrf == new.vrf)
        });
        // `Map.lookup sppVrf psVRFKeyHashes == expectedOccurrences`: exactly its own reference
        // to the key, if it has one.
        let vrf = self.vrf.get(&new.vrf).copied() != own_vrf.then_some(1);
        let own_bls = |key| {
            held.is_some_and(|h| {
                h.active.bls == Some(key) || h.future.and_then(|future| future.bls) == Some(key)
            })
        };
        let bls = new
            .bls
            .is_some_and(|key| self.bls.contains(&key) && !own_bls(key));
        Clash { vrf, bls }
    }

    /// Takes the keys of a registration that [`Self::clash`] has nothing against, and gives back
    /// those of the future parameters it replaces (`Pool.hs` L281-282, L298-321, L333-334).
    pub fn claim(&mut self, held: Option<&Held>, new: &OwnKeys) {
        match held {
            None => self.hold_vrf(new.vrf),
            Some(Held { active, future }) => {
                let future_vrf = future.map(|f| f.vrf);
                if future_vrf != Some(new.vrf) {
                    if let Some(old) = future_vrf.filter(|old| *old != active.vrf) {
                        self.release_vrf(&old);
                    }
                    if new.vrf != active.vrf {
                        self.hold_vrf(new.vrf);
                    }
                }
                let future_bls = future.and_then(|f| f.bls);
                if let Some(old) = future_bls.filter(|old| Some(*old) != active.bls) {
                    self.bls.remove(&old);
                }
            }
        }
        self.bls.extend(new.bls);
    }

    /// POOLREAP's part (`PoolReap.hs` L104-139): a pool gives back the active key that its future
    /// parameters replace, and a pool that retires gives back both, since its future parameters
    /// are never adopted.
    fn release_at_boundary<'a>(&mut self, pools: impl Iterator<Item = (&'a Held, bool)>) {
        let mut bls = Vec::new();
        for (Held { active, future }, retires) in pools {
            let (vrf_goes, bls_goes) = match future {
                None => (retires, retires),
                Some(future) => (active.vrf != future.vrf, active.bls != future.bls),
            };
            if vrf_goes {
                self.release_vrf(&active.vrf);
            }
            if bls_goes {
                bls.extend(active.bls);
            }
            if let (Some(future), true) = (future, retires) {
                self.release_vrf(&future.vrf);
                bls.extend(future.bls);
            }
        }
        for key in bls {
            self.bls.remove(&key);
        }
    }
}

/// What pool `id` holds, `None` when it is not registered.
pub fn held(
    active: &HashMap<Hash28, PoolRegistration>,
    future: &imbl::HashMap<Hash28, PoolRegistration>,
    id: &Hash28,
) -> Option<Held> {
    Some(Held {
        active: OwnKeys::of(active.get(id)?),
        future: future.get(id).map(OwnKeys::of),
    })
}

/// `verifyBlsKey`: whether the registration proves possession of its BLS key, if it has one. A
/// static check: applying a block does not repeat it.
pub fn proves_possession(params: &PoolParams) -> bool {
    params.bls_key.as_ref().is_none_or(|key| {
        dugite_crypto::leios::proves_possession(&key.public_key, &key.possession_proof)
    })
}

/// The state change of a `RegPool` certificate that has been judged (`Pool.hs` L268-283,
/// L325-335).
pub(super) fn apply_registration(
    params: &PoolParams,
    current_epoch: EpochNo,
    certs: &mut CertSubState,
    epochs: &EpochSubState,
) {
    let id = params.operator;
    let before = held(&certs.pool_params, &certs.future_pool_params, &id);
    let mut keys = take_keys(certs);
    keys.claim(before.as_ref(), &OwnKeys::of_certificate(params));
    put_keys(certs, keys);

    let mut pool = PoolRegistration::from_certificate(params);
    if before.is_some() {
        certs.pending_retirements.remove(&id);
        certs.future_pool_params.insert(id, pool);
        tracing::debug!(pool = %id, "Pool registered again, for the next epoch");
    } else {
        pool.bls_key = pool.bls_key.map(|key| activate(key, None, current_epoch));
        Arc::make_mut(&mut certs.pool_params).insert(id, pool);
        certs
            .pool_deposits
            .insert(id, epochs.protocol_params.pool_deposit.0);
        tracing::debug!(pool = %id, "Pool registered");
    }
}

/// `mkStakePoolState`'s `registerBlsKey` (cardano-ledger-core 12.0.1 `State/StakePool.hs`
/// L341-351): a key the pool has already keeps its age.
fn activate(
    key: RegisteredBlsKey,
    current: Option<&RegisteredBlsKey>,
    epoch: EpochNo,
) -> RegisteredBlsKey {
    let public_key = match key {
        RegisteredBlsKey::Future(key) => key.public_key,
        RegisteredBlsKey::Active { public_key, .. } => public_key,
    };
    let registered_in = match current {
        Some(RegisteredBlsKey::Active {
            public_key: held,
            registered_in,
        }) if *held == public_key => *registered_in,
        _ => epoch,
    };
    RegisteredBlsKey::Active {
        public_key,
        registered_in,
    }
}

fn take_keys(certs: &mut CertSubState) -> KeysInUse {
    KeysInUse {
        vrf: std::mem::take(&mut certs.vrf_key_hashes),
        bls: std::mem::take(&mut certs.bls_key_hashes),
    }
}

fn put_keys(certs: &mut CertSubState, keys: KeysInUse) {
    certs.vrf_key_hashes = keys.vrf;
    certs.bls_key_hashes = keys.bls;
}

/// The fork: Conway does not keep the VRF keys as Dijkstra needs them and knows no BLS keys
/// (`Dijkstra/Translation.hs`, `TranslateEra DijkstraEra PState`).
pub(crate) fn recount_keys(certs: &mut CertSubState) {
    let keys = KeysInUse::recount(&certs.pool_params, &certs.future_pool_params);
    put_keys(certs, keys);
}

/// The POOLREAP rule (`PoolReap.hs` L85-200). Unlike Conway's it does not adopt the future
/// parameters, and it takes the votes of the pools that retire off every proposal.
pub(super) fn reap(
    new_epoch: EpochNo,
    certs: &mut CertSubState,
    gov: &mut GovSubState,
    epochs: &mut EpochSubState,
) {
    // Ascending, so that logs and the order of refunds do not depend on a hash seed.
    let mut retiring: Vec<Hash28> = certs
        .pending_retirements
        .iter()
        .filter(|(_, epoch)| **epoch == new_epoch)
        .map(|(id, _)| *id)
        .collect();
    retiring.sort_unstable();

    // Only a pool with future parameters or one that retires gives anything back.
    let concerned: std::collections::BTreeSet<Hash28> = retiring
        .iter()
        .chain(certs.future_pool_params.keys())
        .copied()
        .collect();
    let holds: Vec<(Held, bool)> = concerned
        .iter()
        .filter_map(|id| {
            let held = held(&certs.pool_params, &certs.future_pool_params, id)?;
            Some((held, retiring.binary_search(id).is_ok()))
        })
        .collect();
    let mut keys = take_keys(certs);
    keys.release_at_boundary(holds.iter().map(|(held, retires)| (held, *retires)));
    put_keys(certs, keys);

    super::epoch_steps::remove_retired_pools(new_epoch, &retiring, certs, epochs);
    if !retiring.is_empty() {
        crate::state::governance::remove_pool_votes(gov, &retiring);
    }
}

/// The POOLUPDATE rule (`PoolUpdate.hs` L69-91), after the mark snapshot: the delegators of a
/// pool see its new parameters an epoch before they count.
pub(super) fn adopt_future_params(new_epoch: EpochNo, certs: &mut CertSubState) {
    let future = std::mem::take(&mut certs.future_pool_params);
    if future.is_empty() {
        return;
    }
    let pools = Arc::make_mut(&mut certs.pool_params);
    for (id, mut params) in future {
        // The parameters of a pool that retired are dropped.
        let Some(current) = pools.get_mut(&id) else {
            continue;
        };
        params.bls_key = params.bls_key.take().map(|key| {
            activate(
                key,
                current.bls_key.as_ref(),
                EpochNo(new_epoch.0.saturating_add(1)),
            )
        });
        *current = params;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::transaction::{PoolBlsKey, Rational};
    use dugite_primitives::value::Lovelace;
    use std::collections::BTreeSet;

    fn params(pool: u8, vrf: u8, bls: Option<u8>) -> PoolParams {
        PoolParams {
            operator: Hash28::from_bytes([pool; 28]),
            vrf_keyhash: Hash32::from_bytes([vrf; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin: Rational {
                numerator: 0,
                denominator: 1,
            },
            reward_account: [&[0xe0][..], &[pool; 28]].concat(),
            pool_owners: Vec::new(),
            relays: Vec::new(),
            pool_metadata: None,
            bls_key: bls.map(|key| PoolBlsKey {
                public_key: vec![key; PoolBlsKey::PUBLIC_KEY_SIZE],
                possession_proof: vec![0; PoolBlsKey::POSSESSION_PROOF_SIZE],
            }),
        }
    }

    /// Every key that pools other than `id` use, in active or future parameters.
    fn keys_of_others(certs: &CertSubState, id: &Hash28) -> (BTreeSet<Hash32>, BTreeSet<Hash32>) {
        let pools = certs.pool_params.iter().chain(&certs.future_pool_params);
        let others: Vec<OwnKeys> = pools
            .filter(|(other, _)| *other != id)
            .map(|(_, pool)| OwnKeys::of(pool))
            .collect();
        (
            others.iter().map(|keys| keys.vrf).collect(),
            others.iter().filter_map(|keys| keys.bls).collect(),
        )
    }

    /// Registrations, retirements and epoch boundaries in many orders, with few pools and fewer
    /// keys. After each step the keys in use are those a fresh count of the pools gives, which
    /// is the invariant of `Pool.hs` L180-198, and a registration is refused exactly when
    /// another pool uses its key.
    #[test]
    fn the_keys_in_use_are_always_those_of_the_pools() {
        let params_in_force =
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        let mut seen = [0u32; 6];
        for seed in 0..200u64 {
            let state = crate::state::LedgerState::new(params_in_force.clone());
            let (mut certs, mut gov, mut epochs) = (state.certs, state.gov, state.epochs);
            let mut epoch = 100;
            let mut random = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut below = |n: u64| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                (random >> 20) % n
            };
            for _ in 0..60 {
                let pool = below(4) as u8;
                match below(8) {
                    0..=4 => {
                        let bls = below(6) as u8;
                        let cert = params(pool, below(5) as u8, (bls < 5).then_some(bls));
                        let new = OwnKeys::of_certificate(&cert);
                        let id = cert.operator;
                        let held = held(&certs.pool_params, &certs.future_pool_params, &id);
                        let keys = KeysInUse {
                            vrf: certs.vrf_key_hashes.clone(),
                            bls: certs.bls_key_hashes.clone(),
                        };
                        let clash = keys.clash(held.as_ref(), &new);
                        let (vrf, bls) = keys_of_others(&certs, &id);
                        assert_eq!(clash.vrf, vrf.contains(&new.vrf), "seed {seed}");
                        assert_eq!(clash.bls, new.bls.is_some_and(|key| bls.contains(&key)));
                        seen[0] += u32::from(clash.vrf);
                        seen[1] += u32::from(clash.bls);
                        if clash == Clash::default() {
                            seen[2] += u32::from(held.is_some_and(|h| h.future.is_some()));
                            apply_registration(&cert, EpochNo(epoch), &mut certs, &epochs);
                            assert!(!certs.pending_retirements.contains_key(&id));
                        }
                    }
                    5 => {
                        let id = Hash28::from_bytes([pool; 28]);
                        if certs.pool_params.contains_key(&id) {
                            let after = 1 + below(2);
                            certs.pending_retirements.insert(id, EpochNo(epoch + after));
                        }
                    }
                    _ => {
                        epoch += 1;
                        let retires: Vec<Hash28> = certs
                            .pending_retirements
                            .iter()
                            .filter(|(_, at)| at.0 == epoch)
                            .map(|(id, _)| *id)
                            .collect();
                        seen[3] += retires.len() as u32;
                        seen[4] += certs.future_pool_params.len() as u32;
                        seen[5] += retires
                            .iter()
                            .filter(|id| certs.future_pool_params.contains_key(*id))
                            .count() as u32;
                        reap(EpochNo(epoch), &mut certs, &mut gov, &mut epochs);
                        adopt_future_params(EpochNo(epoch), &mut certs);
                        assert!(certs.future_pool_params.is_empty());
                        assert!(retires.iter().all(|id| !certs.pool_params.contains_key(id)));
                    }
                }
                let counted = KeysInUse::recount(&certs.pool_params, &certs.future_pool_params);
                assert_eq!(certs.vrf_key_hashes, counted.vrf, "seed {seed}");
                assert_eq!(certs.bls_key_hashes, counted.bls, "seed {seed}");
            }
        }
        // A retirement clears with a registration after it, so the last case needs a
        // registration first and then the retirement.
        assert!(seen.iter().all(|n| *n > 20), "{seen:?}");
    }

    /// A key counts its age from the epoch it is first active in: the current one for a new
    /// pool, the one after the boundary's for a new key of a pool. The same key keeps its age.
    #[test]
    fn a_bls_key_counts_its_age_from_when_it_became_active() {
        let state = crate::state::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let (mut certs, epochs) = (state.certs, state.epochs);
        let id = Hash28::from_bytes([1; 28]);
        let register = |certs: &mut CertSubState, epoch, key| {
            apply_registration(&params(1, 1, key), EpochNo(epoch), certs, &epochs)
        };
        let active = |certs: &CertSubState| match &certs.pool_params[&id].bls_key {
            Some(RegisteredBlsKey::Active {
                public_key,
                registered_in,
            }) => Some((public_key[0], registered_in.0)),
            Some(RegisteredBlsKey::Future(_)) => panic!("an active pool has a key with an age"),
            None => None,
        };
        register(&mut certs, 10, Some(7));
        assert_eq!(active(&certs), Some((7, 10)));

        register(&mut certs, 12, Some(7));
        adopt_future_params(EpochNo(13), &mut certs);
        assert_eq!(active(&certs), Some((7, 10)));

        register(&mut certs, 13, Some(8));
        assert_eq!(active(&certs), Some((7, 10)));
        adopt_future_params(EpochNo(14), &mut certs);
        assert_eq!(active(&certs), Some((8, 15)));

        register(&mut certs, 14, None);
        adopt_future_params(EpochNo(15), &mut certs);
        assert_eq!(active(&certs), None);
    }
}
