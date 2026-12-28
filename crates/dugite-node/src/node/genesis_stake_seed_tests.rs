//! Genesis stake snapshots on an epoch-0 Shelley trigger, through the real
//! from-genesis path (`Node::init_fresh_ledger`) and real block application.
//!
//! cardano-node 11.2.x ships ouroboros-consensus-cardano 5.4.0.1, whose
//! `Ouroboros/Consensus/Cardano/Node.hs:398-408` `seedInitialStakeSnapshots`
//! (applied in `shelleyInjection`, `:936-946`) sets go = set = mark from the
//! genesis stake when the era current at slot 0 is Shelley-based. The reward
//! update computed during epoch 1 then reads a non-empty `go` and the epoch-0
//! blocks (`nesBprev`), so the first rewards are paid at the 1→2 boundary.
//! Without the seed, `go` is empty until the 1→2 rotation and the first
//! rewards come one epoch late, at 2→3 — which split the local devnet at the
//! first reward withdrawal against a cardano-node 11.2.2 peer.

use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{
    Block, BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion as HeaderPv, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::era_tag_tests::triggers_up_to;
use crate::genesis::ShelleyGenesis;

/// Local devnet magic: not in the known-network table. With
/// `TestShelleyHardForkAtEpoch: 0`, as in the devnet's configuration, the genesis
/// ledger is Shelley-based.
pub(super) const DEVNET_MAGIC: u64 = 42;
pub(super) const EPOCH_LENGTH: u64 = 200;
/// Block cadence in slots: 40 blocks per epoch, all from the genesis pool.
pub(super) const BLOCK_EVERY: u64 = 5;

const ISSUER_VKEY: [u8; 32] = [0x11; 32];
const STAKE_KEY_HASH: [u8; 28] = [0x22; 28];
const PAYMENT_KEY_HASH: [u8; 28] = [0x33; 28];

fn pool_id() -> Hash28 {
    blake2b_224(&ISSUER_VKEY)
}

fn stake_cred() -> Hash32 {
    let mut padded = [0u8; 32];
    padded[..28].copy_from_slice(&STAKE_KEY_HASH);
    Hash32::from_bytes(padded)
}

/// Preprod magic: Shelley is triggered at epoch 4, so the genesis ledger is
/// Byron and `seedInitialStakeSnapshots` never runs.
const PREPROD_MAGIC: u64 = 1;
/// Preview magic: Shelley is triggered at epoch 0, but preview's genesis has
/// `"staking": null`.
const PREVIEW_MAGIC: u64 = 2;

/// A devnet-shaped Shelley genesis: one pool, one delegator whose base
/// address holds the initial funds.
fn devnet_genesis() -> ShelleyGenesis {
    genesis_json(DEVNET_MAGIC, true)
}

/// The same genesis with the given magic, and with `staking` either the
/// one-pool block or `null`.
fn genesis_json(magic: u64, with_staking: bool) -> ShelleyGenesis {
    genesis_json_with_supply(magic, with_staking, 45_000_000_000_000_000)
}

/// [`genesis_json`] with the genesis `maxLovelaceSupply` given.
pub(super) fn genesis_json_with_supply(
    magic: u64,
    with_staking: bool,
    supply: u64,
) -> ShelleyGenesis {
    let pool_hex = hex::encode(pool_id().as_bytes());
    let stake_hex = hex::encode(STAKE_KEY_HASH);
    // Base address, key/key, testnet: header 0x00.
    let mut addr = vec![0x00u8];
    addr.extend_from_slice(&PAYMENT_KEY_HASH);
    addr.extend_from_slice(&STAKE_KEY_HASH);
    let addr_hex = hex::encode(addr);
    let staking = if with_staking {
        format!(
            r#"{{
                "pools": {{
                    "{pool_hex}": {{
                        "cost": 340000000,
                        "margin": 0.1,
                        "metadata": null,
                        "owners": ["{stake_hex}"],
                        "pledge": 0,
                        "poolId": "{pool_hex}",
                        "vrf": "{vrf}",
                        "relays": [],
                        "rewardAccount": {{
                            "credential": {{ "keyHash": "{stake_hex}" }},
                            "network": "Testnet"
                        }}
                    }}
                }},
                "stake": {{ "{stake_hex}": "{pool_hex}" }}
            }}"#,
            vrf = hex::encode([0x44u8; 32]),
        )
    } else {
        "null".to_string()
    };
    let json = format!(
        r#"{{
            "networkMagic": {magic},
            "networkId": "Testnet",
            "systemStart": "2026-01-01T00:00:00Z",
            "activeSlotsCoeff": 0.1,
            "securityParam": 2,
            "epochLength": {EPOCH_LENGTH},
            "slotLength": 1,
            "maxLovelaceSupply": {supply},
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {{}}, "updateQuorum": 1,
            "protocolParams": {{
                "extraEntropy": {{ "tag": "NeutralNonce" }}, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "decentralisationParam": 0,
                "protocolVersion": {{ "major": 10, "minor": 0 }}
            }},
            "initialFunds": {{ "{addr_hex}": 10000000000000 }},
            "staking": {staking}
        }}"#,
    );
    serde_json::from_str(&json).expect("genesis parses")
}

/// A ledger at genesis for a Conway-from-genesis devnet, seeded through the
/// production `init_fresh_ledger` path.
fn genesis_ledger() -> LedgerState {
    let triggers: Vec<_> = triggers_up_to(Era::Conway).into_iter().collect();
    ledger_with_triggers(&devnet_genesis(), DEVNET_MAGIC, &triggers)
}

/// A ledger at genesis for `genesis` under `magic`, through the production
/// `init_fresh_ledger` path. The magic selects the Shelley transition epoch; the
/// devnet's, which is of no known network, has it configured at 0.
fn ledger_for(genesis: &ShelleyGenesis, magic: u64) -> LedgerState {
    let known = super::epoch::shelley_transition_epoch_for_magic(magic).is_some();
    let triggers: &[(Era, u64)] = if known { &[] } else { &[(Era::Shelley, 0)] };
    ledger_with_triggers(genesis, magic, triggers)
}

/// [`ledger_for`] with configured hard-fork epochs, which go before the magic's.
fn ledger_with_triggers(
    genesis: &ShelleyGenesis,
    magic: u64,
    triggers: &[(Era, u64)],
) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    genesis.apply_to_protocol_params(&mut params);
    let config = super::Node::build_genesis_config(
        Some(genesis),
        Some(Hash32::from_bytes([0x07; 32])),
        magic,
        21_600,
        20_000,
        None,
        triggers.iter().copied().collect(),
    )
    .unwrap();
    super::Node::init_fresh_ledger(
        &params,
        &params,
        Some(genesis),
        &config,
        &[],
        None,
        &Default::default(),
    )
}

pub(super) fn pool_block(slot: u64, block_no: u64, prev_hash: Hash32) -> Block {
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&block_no.to_be_bytes());
    hash[31] = 0xB1;
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes(hash),
            prev_hash,
            issuer_vkey: ISSUER_VKEY.to_vec(),
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![0x42; 32],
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
            protocol_version: HeaderPv {
                major: 10,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![],
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

pub(super) fn total_rewards(ledger: &LedgerState) -> u64 {
    ledger.certs.reward_accounts.values().map(|l| l.0).sum()
}

/// Apply pool blocks every `BLOCK_EVERY` slots, starting at `next`, up to and
/// including the first block at or after slot `until`.
pub(super) fn apply_until(ledger: &mut LedgerState, next: &mut (u64, u64, Hash32), until: u64) {
    loop {
        let (slot, block_no, prev) = *next;
        let block = pool_block(slot, block_no, prev);
        ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .unwrap_or_else(|e| panic!("block at slot {slot} rejected: {e}"));
        *next = (slot + BLOCK_EVERY, block_no + 1, *block.hash());
        if slot >= until {
            return;
        }
    }
}

/// The deposits a genesis ledger holds, through `Node::init_fresh_ledger` (the path of
/// a node start and of the snapshot dump alike).
///
/// cardano-ledger 8af7a3a915, `Shelley/Transition.hs`: `injectStakePools` stores each
/// pool as `mkStakePoolState epoch ppPoolDeposit mempty params`, and
/// `injectStakeCredentials` registers each `sgsStake` credential with
/// `deposit = ppKeyDeposit`. `utxosDeposited` itself starts at zero
/// (`createInitialState`: `smartUTxOState pp initialUtxo zero zero govState zero`) and
/// neither function adds to it; the first epoch boundary recomputes it from the
/// stored deposits (`totalObligation`).
#[test]
fn the_genesis_pool_and_its_staker_hold_their_deposits() {
    let ledger = genesis_ledger();
    let params = &ledger.epochs.protocol_params;
    assert_eq!(
        (params.pool_deposit.0, params.key_deposit.0),
        (500_000_000, 2_000_000),
        "the deposits of the genesis file"
    );

    assert_eq!(
        ledger.certs.pool_deposits.get(&pool_id()).copied(),
        Some(500_000_000)
    );
    assert_eq!(ledger.certs.pool_deposits.len(), 1);
    assert_eq!(
        ledger.certs.stake_key_deposits.get(&stake_cred()).copied(),
        Some(2_000_000)
    );
    assert_eq!(ledger.certs.stake_key_deposits.len(), 1);
    assert_eq!(
        ledger.certs.total_stake_key_deposits, 0,
        "the pot is not credited at genesis"
    );
}

/// The genesis snapshots: go = set = mark = the genesis stake, as cardano-node
/// 11.2.x's `seedInitialStakeSnapshots` leaves them on an epoch-0 trigger.
#[test]
fn epoch0_trigger_seeds_go_and_set_from_genesis_mark() {
    let ledger = genesis_ledger();
    assert_eq!(ledger.era, Era::Conway, "devnet genesis boots in Conway");
    let snaps = &ledger.epochs.snapshots;
    let mark = snaps.mark.as_ref().expect("genesis staking seeds mark");
    let pool_stake = mark.pool_stake.get(&pool_id()).copied().map(|l| l.0);
    assert_eq!(pool_stake, Some(10_000_000_000_000), "mark = genesis stake");
    // mark's pool parameters are the genesis pool's (`sgsPools`).
    let params = mark
        .pool_params
        .get(&pool_id())
        .expect("mark carries the genesis pool's parameters");
    assert_eq!(mark.pool_params.len(), 1, "exactly the one genesis pool");
    assert_eq!(params.cost.0, 340_000_000, "genesis pool cost");
    assert_eq!(params.pledge.0, 0, "genesis pool pledge");
    assert_eq!(
        (params.margin_numerator, params.margin_denominator),
        (1, 10),
        "genesis pool margin"
    );
    assert_eq!(
        params.owners,
        vec![Hash28::from_bytes(STAKE_KEY_HASH)],
        "genesis pool owners"
    );
    let set = snaps
        .set
        .as_ref()
        .expect("epoch-0 trigger seeds set = mark");
    let go = snaps.go.as_ref().expect("epoch-0 trigger seeds go = set");
    for (name, s) in [("set", set), ("go", go)] {
        assert_eq!(s.pool_stake, mark.pool_stake, "{name}.pool_stake = mark");
        assert_eq!(
            *s.stake_distribution, *mark.stake_distribution,
            "{name}.stake = mark"
        );
        assert_eq!(
            *s.delegations, *mark.delegations,
            "{name}.delegations = mark"
        );
        assert_eq!(
            *s.pool_params, *mark.pool_params,
            "{name}.pool_params = mark"
        );
    }
    assert_eq!(snaps.ss_fee.0, 0, "ssFee untouched");
}

/// The real path: blocks forged by the genesis pool in epoch 0 are rewarded
/// at the 1→2 boundary (Haskell 11.2.x), not first at 2→3.
#[test]
fn epoch0_trigger_pays_first_rewards_at_one_to_two_boundary() {
    let mut ledger = genesis_ledger();
    let genesis_reserves = ledger.epochs.reserves.0;
    let genesis_treasury = ledger.epochs.treasury.0;
    let mut next = (BLOCK_EVERY, 1u64, Hash32::ZERO);

    // Epoch 0, then the first block of epoch 1 crosses 0→1. The reward update
    // applied there was computed with nesBprev = genesis (no blocks): nothing.
    apply_until(&mut ledger, &mut next, EPOCH_LENGTH);
    assert_eq!(ledger.epoch.0, 1);
    assert_eq!(total_rewards(&ledger), 0, "no rewards at 0→1 (bprev empty)");
    // With nesBprev empty and d = 0, eta = 0 so the expansion is 0, and there
    // are no fees: the 0→1 reward update moves nothing between the pots. The
    // seeded `go` must not make it pay out a boundary early.
    assert_eq!(
        ledger.epochs.reserves.0, genesis_reserves,
        "reserves unchanged across 0→1"
    );
    assert_eq!(
        ledger.epochs.treasury.0, genesis_treasury,
        "treasury unchanged across 0→1"
    );

    // Epoch 1, then the first block of epoch 2 crosses 1→2. The reward update
    // computed during epoch 1 reads go = the seeded genesis stake and the 40
    // epoch-0 blocks.
    apply_until(&mut ledger, &mut next, 2 * EPOCH_LENGTH);
    assert_eq!(ledger.epoch.0, 2);
    let at_one_to_two = total_rewards(&ledger);
    assert!(
        at_one_to_two > 0,
        "cardano-node 11.2.x pays the epoch-0 blocks' rewards at the 1→2 \
         boundary; dugite paid {at_one_to_two}"
    );
    let delegator = ledger
        .certs
        .reward_accounts
        .get(&stake_cred())
        .copied()
        .map(|l| l.0)
        .unwrap_or(0);
    assert_eq!(
        delegator, at_one_to_two,
        "the only account (pool reward account = delegator) holds them"
    );
}

/// A genesis with funds and staking on a chain that starts in Byron (preprod: Shelley at epoch
/// 4). cardano-node's `perEraInjections` leaves a Byron ledger as it is
/// (ouroboros-consensus 5.5.0.0, `Cardano/Node.hs` L879-946), so nothing of it is in the
/// ledger. The same genesis under the devnet's magic is seeded in full.
#[test]
fn a_chain_that_starts_in_byron_gets_no_shelley_funds_or_staking() {
    let counts = |ledger: &LedgerState| {
        let snaps = &ledger.epochs.snapshots;
        (
            ledger.utxo.utxo_set.len(),
            ledger.certs.pool_params.len(),
            ledger.certs.delegations.len(),
            ledger.certs.reward_accounts.len(),
            [&snaps.mark, &snaps.set, &snaps.go].map(|s| s.is_some()),
        )
    };
    let genesis = genesis_json(PREPROD_MAGIC, true);
    let byron = ledger_for(&genesis, PREPROD_MAGIC);
    assert_eq!(counts(&byron), (0, 0, 0, 0, [false; 3]));
    assert_eq!(byron.epochs.reserves.0, genesis.max_lovelace_supply);

    let shelley_based = ledger_for(&genesis, DEVNET_MAGIC);
    assert_eq!(counts(&shelley_based), (1, 1, 1, 1, [true; 3]));
    assert!(shelley_based.epochs.reserves.0 < genesis.max_lovelace_supply);
}

/// The configured Shelley epoch, not the network magic, decides whether the genesis stake is in
/// the snapshots: the magic of a network that starts in Byron with Shelley configured at epoch
/// 0, and a devnet magic with Shelley configured later.
#[test]
fn the_configured_shelley_epoch_decides_the_genesis_snapshots() {
    for (magic, shelley_at, seeded) in [(PREPROD_MAGIC, 0, true), (DEVNET_MAGIC, 4, false)] {
        let genesis = genesis_json(magic, true);
        let ledger = ledger_with_triggers(&genesis, magic, &[(Era::Shelley, shelley_at)]);
        let snaps = &ledger.epochs.snapshots;
        let stake = [&snaps.mark, &snaps.set, &snaps.go].map(|snapshot| {
            snapshot
                .as_ref()
                .and_then(|s| s.pool_stake.get(&pool_id()))
                .map(|stake| stake.0)
        });
        let expected = seeded.then_some(10_000_000_000_000);
        assert_eq!(
            stake, [expected; 3],
            "mark, set, go for magic {magic}, Shelley at epoch {shelley_at}"
        );
    }
}

/// Negative gate: a preview-shaped genesis — Shelley triggered at epoch 0 but
/// `"staking": null`. `mark` stays empty, so the seed returns early and every
/// snapshot stays `None` (Haskell: empty snapshots).
#[test]
fn epoch0_trigger_without_staking_leaves_every_snapshot_unset() {
    let ledger = ledger_for(&genesis_json(PREVIEW_MAGIC, false), PREVIEW_MAGIC);
    let snaps = &ledger.epochs.snapshots;
    assert!(snaps.mark.is_none(), "no staking: mark unset");
    assert!(snaps.set.is_none(), "no staking: set unset");
    assert!(snaps.go.is_none(), "no staking: go unset");
}

/// cardano-node refuses a genesis that delegates to a pool it does not list:
/// `error $ delegationInvariantMsg` (cardano-ledger 8af7a3a915a2,
/// `Shelley/Transition.hs` L299 and L586).
#[test]
#[should_panic(expected = "which the genesis does not register")]
fn a_genesis_delegation_to_an_unlisted_pool_is_refused() {
    let mut genesis = devnet_genesis();
    let staking = genesis.staking.as_mut().expect("the devnet genesis stakes");
    assert!(!staking.stake.is_empty());
    staking.pools = Default::default();
    ledger_for(&genesis, DEVNET_MAGIC);
}

/// Every shipped genesis still seeds a ledger, and so does a staked one made by
/// `cardano-cli conway genesis create-testnet-data`, which the local devnet uses.
#[test]
fn the_shipped_and_devnet_genesis_files_still_seed_a_ledger() {
    for (file, pools, stake) in [
        ("../../config/mainnet/shelley-genesis.json", 0, 0),
        ("../../config/preprod/shelley-genesis.json", 0, 0),
        ("../../config/preview/shelley-genesis.json", 0, 0),
        (
            "tests/fixtures/cardano-cli-11.7-genesis/shelley-genesis.json",
            1,
            20,
        ),
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let (genesis, _) = ShelleyGenesis::load_with_hash(&path).expect(file);
        let ledger = ledger_for(&genesis, genesis.network_magic);
        assert_eq!(ledger.certs.pool_params.len(), pools, "{file}");
        assert_eq!(ledger.certs.delegations.len(), stake, "{file}");
    }
}
