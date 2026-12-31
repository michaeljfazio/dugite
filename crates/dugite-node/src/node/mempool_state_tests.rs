//! A submitted tx is judged in the state that the pooled txs leave, not in the ledger's alone:
//! accounts, DReps, pools and proposals as well as outputs.
//!
//! The reference is cardano-node 11.2.4: `validateNewTransaction` applies the tx to
//! `isLedgerState` (ouroboros-consensus `Mempool/Impl/Common.hs` L385-399), which the rules of
//! cardano-ledger have moved on with every pooled tx (`prependMempoolDiffs isLedgerState st'`).
//! What each rule then finds is cited at its case.

use super::era_tag_tests::Harness;
use super::forge_snapshot::{
    mempool_slot, pool_base, pooled_tx_verdict, sync_pool, PooledTxRefusal,
};
use super::mempool_chain_tests::{conway, key, out, setup, FEE};
use super::serve::{admit_n2c_tx, LedgerTxValidator};
use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::state::{BlockValidationMode, CertSubState, GovernanceState};
use dugite_ledger::validation::{Contains, ValidationContext};
use dugite_ledger::LedgerState;
use dugite_mempool::{KeptSoFarView, Mempool, MempoolRemoveReason};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::*;
use dugite_primitives::value::{AssetName, Lovelace};
use std::collections::BTreeMap;
use std::sync::Arc;

const COIN: u64 = 1_000_000_000_000;
const REWARD: u64 = 5_000_000;
const KEY_DEPOSIT: Lovelace = Lovelace(2_000_000);
const DREP_DEPOSIT: Lovelace = Lovelace(500_000_000);
const POOL_DEPOSIT: u64 = 500_000_000;
const ACTION_DEPOSIT: Lovelace = Lovelace(100_000_000_000);

/// The holder of role `i`: 1 to 4 have an account with [`REWARD`] on it.
fn role(i: u8) -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[i; 32]).expect("key")
}

fn id(i: u8) -> Hash28 {
    role(i).verification_key().hash()
}

fn cred(i: u8) -> Credential {
    Credential::VerificationKey(id(i))
}

fn account(i: u8) -> Vec<u8> {
    [&[0xE0][..], id(i).as_bytes()].concat()
}

fn funding(n: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([n; 32]),
        index: 0xF,
    }
}

/// A Conway tx that spends the output `n` of the chain (or the one named), does what `fill` says and is signed by
/// every role in `by`. `spends` is what it pays besides the fee, `gains` what it gets.
struct Tx {
    input: TransactionInput,
    coin: u64,
    by: Vec<u8>,
    spends: u64,
    gains: u64,
    body: TransactionBody,
    /// Its script fails: `is_valid = false`.
    fails: bool,
    era: Era,
}

impl Tx {
    fn new(n: u8, by: &[u8]) -> Self {
        Tx {
            input: funding(n),
            coin: COIN,
            by: by.to_vec(),
            spends: 0,
            gains: 0,
            body: TransactionBody::default(),
            fails: false,
            era: Era::Conway,
        }
    }

    /// It spends the output of `parent` instead.
    fn after(mut self, parent: &Transaction) -> Self {
        // One whose script fails makes only its collateral return.
        let (index, output) = match parent.is_valid {
            true => (0, &parent.body.outputs[0]),
            false => (
                1,
                parent.body.collateral_return.as_ref().expect("it has one"),
            ),
        };
        self.input = TransactionInput {
            transaction_id: parent.hash,
            index,
        };
        self.coin = output.value.coin.0;
        self
    }

    /// It says that its script fails, which is true.
    fn fails(mut self) -> Self {
        self.fails = true;
        self
    }

    fn withdraws(mut self, i: u8, amount: u64) -> Self {
        self.gains += amount;
        self.body.withdrawals.insert(account(i), Lovelace(amount));
        self
    }

    fn certifies(mut self, cert: Certificate) -> Self {
        match &cert {
            Certificate::ConwayStakeRegistration { deposit, .. }
            | Certificate::RegDRep { deposit, .. } => self.spends += deposit.0,
            Certificate::StakeRegistration(_) => self.spends += KEY_DEPOSIT.0,
            Certificate::StakeDeregistration(_) => self.gains += KEY_DEPOSIT.0,
            Certificate::ConwayStakeDeregistration { refund, .. }
            | Certificate::UnregDRep { refund, .. } => self.gains += refund.0,
            _ => {}
        }
        self.body.certificates.push(cert);
        self
    }

    /// The first registration of a pool, which pays the deposit; `again` pays none.
    fn registers_pool(self, i: u8, again: bool) -> Self {
        self.registers_pool_with(i, i, again)
    }

    /// With the VRF key `vrf`.
    fn registers_pool_with(mut self, i: u8, vrf: u8, again: bool) -> Self {
        if !again {
            self.spends += POOL_DEPOSIT;
        }
        self.certifies(Certificate::PoolRegistration(PoolParams {
            operator: id(i),
            vrf_keyhash: Hash32::from_bytes([vrf; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(400_000_000),
            margin: Rational {
                numerator: 0,
                denominator: 1,
            },
            reward_account: account(1),
            pool_owners: vec![],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }))
    }

    fn proposes(mut self) -> Self {
        self.spends += ACTION_DEPOSIT.0;
        self.body.proposal_procedures.push(ProposalProcedure {
            deposit: ACTION_DEPOSIT,
            return_addr: account(1),
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        });
        self
    }

    fn votes(self, i: u8, proposal: Hash32) -> Self {
        self.votes_as(Voter::DRep(cred(i)), proposal)
    }

    fn votes_as(mut self, voter: Voter, proposal: Hash32) -> Self {
        let action = GovActionId {
            transaction_id: proposal,
            action_index: 0,
        };
        let vote = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let ballot = BTreeMap::from([(action, vote)]);
        self.body.voting_procedures.insert(voter, ballot);
        self
    }

    fn bytes(self) -> Vec<u8> {
        let owner = key();
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.era = self.era;
        tx.body = self.body;
        tx.body.fee = Lovelace(FEE);
        tx.body.inputs = vec![self.input];
        let left = self.coin - FEE + self.gains - self.spends;
        tx.body.outputs = vec![out(&owner, left)];
        if self.fails {
            tx.is_valid = false;
            let error = dugite_uplc::term::Term::Error;
            let lam = |body| dugite_uplc::term::Term::Lam(std::rc::Rc::new(body));
            let script = dugite_uplc::Program {
                version: dugite_uplc::Program::version_triple(1, 0, 0),
                term: lam(lam(error)),
            }
            .to_cbor()
            .expect("encodes");
            let policy = dugite_primitives::hash::blake2b_224_tagged(1, &script);
            let token = BTreeMap::from([(AssetName(b"T".to_vec()), 1)]);
            tx.body.mint.insert(policy, token);
            let token = BTreeMap::from([(AssetName(b"T".to_vec()), 1)]);
            tx.body.outputs[0].value.multi_asset.insert(policy, token);
            tx.body.collateral = tx.body.inputs.clone();
            tx.body.collateral_return = Some(out(&owner, self.coin - 2 * FEE));
            tx.witness_set.plutus_v1_scripts = vec![script];
            tx.witness_set.redeemers = vec![Redeemer {
                tag: RedeemerTag::Mint,
                index: 0,
                data: PlutusData::Integer(0.into()),
                ex_units: ExUnits {
                    mem: 100_000,
                    steps: 50_000_000,
                },
            }];
            tx.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
                &tx.witness_set.redeemers,
                &[],
                &cost_models(),
                true,
                false,
                false,
                None,
                None,
                true,
            ));
        }
        // The body is encoded as the era does.
        let hash = decoded(self.era, &dugite_serialization::encode_transaction(&tx)).hash;
        let roles: Vec<_> = self.by.iter().map(|i| role(*i)).collect();
        for sk in std::iter::once(&owner).chain(&roles) {
            tx.witness_set.vkey_witnesses.push(VKeyWitness {
                vkey: sk.verification_key().to_bytes().to_vec(),
                signature: sk.sign(hash.as_bytes()),
            });
        }
        dugite_serialization::encode_transaction(&tx)
    }
}

fn cost_models() -> CostModels {
    CostModels {
        plutus_v1: Some(vec![100; 166]),
        ..Default::default()
    }
}

fn authorises(cold: u8, hot: u8) -> Certificate {
    Certificate::CommitteeHotAuth {
        cold_credential: cred(cold),
        hot_credential: cred(hot),
    }
}

fn resigns(cold: u8) -> Certificate {
    Certificate::CommitteeColdResign {
        cold_credential: cred(cold),
        anchor: None,
    }
}

fn decoded(era: Era, bytes: &[u8]) -> Transaction {
    dugite_serialization::decode_transaction(era.to_era_index() as u16, bytes).expect("decodes")
}

fn registers(i: u8) -> Certificate {
    Certificate::ConwayStakeRegistration {
        credential: cred(i),
        deposit: KEY_DEPOSIT,
    }
}

fn deregisters(i: u8) -> Certificate {
    Certificate::ConwayStakeDeregistration {
        credential: cred(i),
        refund: KEY_DEPOSIT,
    }
}

fn delegates(i: u8, drep: DRep) -> Certificate {
    Certificate::VoteDelegation {
        credential: cred(i),
        drep,
    }
}

fn registers_drep(i: u8) -> Certificate {
    Certificate::RegDRep {
        credential: cred(i),
        deposit: DREP_DEPOSIT,
        anchor: None,
    }
}

fn retires_drep(i: u8) -> Certificate {
    Certificate::UnregDRep {
        credential: cred(i),
        refund: DREP_DEPOSIT,
    }
}

struct Node {
    validator: LedgerTxValidator,
    pool: Arc<Mempool>,
}

/// A Conway ledger (protocol version 10) with an output of [`COIN`] for each tx, and the accounts
/// 1 to 4, delegated to the DRep that abstains. 1 to 3 are the committee.
fn node() -> Node {
    let (validator, pool, ..) = setup(&key());
    fund(&mut validator.ledger.try_write().expect("nobody else"));
    Node { validator, pool }
}

fn fund(ls: &mut LedgerState) {
    ls.era = Era::Conway;
    ls.epochs.protocol_params.cost_models = cost_models();
    for n in 0..=0xFF {
        ls.utxo.utxo_set.insert(funding(n), out(&key(), COIN));
    }
    {
        let gov = Arc::make_mut(&mut ls.gov.governance);
        for i in 1..=3 {
            let member = cred(i).to_typed_hash32();
            gov.committee_expiration.insert(member, EpochNo(100));
        }
        for i in 1..=4 {
            let account = cred(i).to_typed_hash32();
            ls.certs.reward_accounts.insert(account, Lovelace(REWARD));
            ls.certs.stake_key_deposits.insert(account, KEY_DEPOSIT.0);
            ls.certs.total_stake_key_deposits += KEY_DEPOSIT.0;
            Arc::make_mut(&mut ls.gov.governance)
                .vote_delegations
                .insert(account, DRep::Abstain);
        }
    }
}

impl Node {
    fn submit(&self, tx: Tx) -> Result<Hash32, String> {
        let bytes = tx.bytes();
        // The node judges, then inserts.
        let charge = self
            .validator
            .validate_tx_for_mempool(conway(), &bytes)
            .map_err(|e| format!("{e:?}"))?;
        admit_n2c_tx(&self.validator, &self.pool, conway(), &bytes, charge)
            .map_err(|e| format!("{e:?}"))
    }

    /// As an RPC client asks: nothing is inserted.
    fn evaluates(&self, tx: Tx) -> bool {
        dugite_network::TxValidator::validate_tx(&self.validator, conway(), &tx.bytes()).is_ok()
    }

    fn accepts(&self, what: &str, tx: Tx) -> Hash32 {
        self.submit(tx).unwrap_or_else(|e| panic!("{what}: {e}"))
    }

    fn refuses(&self, what: &str, tx: Tx, why: &str) {
        let refused = self.submit(tx).expect_err(what);
        assert!(refused.contains(why), "{what}: {refused}");
    }

    /// Block application, up to the sync of the pool: `txs` in one block. The node also has the
    /// pool give up its state here, to save copies; the verdicts do not depend on it.
    async fn apply(&self, txs: &[Transaction]) {
        let mut ls = self.validator.ledger.write().await;
        let block = next_block(&ls, txs);
        ls.apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("the block applies");
    }

    /// The sync after a block with the txs `mined`.
    async fn sync(&self, mined: &[Hash32]) -> Vec<Hash32> {
        let _window = self.pool.begin_sync().await;
        self.pool
            .remove_txs_with_reason(mined, MempoolRemoveReason::Mined);
        let ls = self.validator.ledger.read().await;
        let slot = mempool_slot(&ls.tip.point).0;
        sync_pool(
            &self.pool,
            &ls,
            ls.era,
            slot,
            &self.validator.slot_config,
            false,
        )
    }

    async fn block_with(&self, mined: &[Hash32]) -> Vec<Hash32> {
        let txs: Vec<_> = mined.iter().map(|h| self.pooled(h)).collect();
        self.apply(&txs).await;
        self.sync(mined).await
    }

    async fn roll_back_to(&self, ledger: &LedgerState) -> Vec<Hash32> {
        *self.validator.ledger.write().await = ledger.clone();
        let _window = self.pool.begin_sync().await;
        let ls = self.validator.ledger.read().await;
        let slot = mempool_slot(&ls.tip.point).0;
        let config = &self.validator.slot_config;
        sync_pool(&self.pool, &ls, ls.era, slot, config, false)
    }

    fn pooled(&self, hash: &Hash32) -> Transaction {
        self.pool.get_tx(hash).expect("pooled")
    }

    /// The state admission judges in is that of the ledger with the pool applied to it in order.
    ///
    /// The reference shares nothing with the mempool's code: every pooled tx is a block of its own
    /// for block application, with full validation. One that is refused is left out.
    async fn assert_state_is_the_pools(&self, after: &str) {
        let ls = self.validator.ledger.read().await;
        let slot = mempool_slot(&ls.tip.point).0;
        // It names every account, so that the state is exact for each.
        let mut probe = Transaction::empty_with_hash(Hash32::ZERO);
        probe.era = Era::Conway;
        probe.body.withdrawals = (1..=ROLES).map(|i| (account(i), Lovelace(0))).collect();
        let base = pool_base(&ls, slot);
        let judge = |tx: &Transaction, view: &KeptSoFarView<'_>, ctx: &_| {
            let config = &self.validator.slot_config;
            pooled_tx_verdict(tx, view, base.params, slot, config, ctx, false)
        };
        let kept = self
            .pool
            .context_after_pool::<PooledTxRefusal>(base, &probe, false, judge)
            .expect("no sync is due");

        let mut reference = ls.clone();
        let mut outputs = Vec::new();
        let mut refused = Vec::new();
        for hash in self.pool.tx_hashes_ordered() {
            let tx = self.pooled(&hash);
            outputs.extend(tx.body.inputs.iter().cloned());
            outputs.extend((0..2).map(|index| TransactionInput {
                transaction_id: hash,
                index,
            }));
            let mut next = reference.clone();
            let block = next_block(&next, &[tx]);
            match next.apply_block(&block, BlockValidationMode::ValidateAll) {
                Ok(_) => reference = next,
                Err(error) => refused.push(format!("{hash}: {error}")),
            }
        }

        let expected = reference.mempool_validation_context();
        assert_eq!(
            shown(&kept),
            shown(&expected),
            "after {after}; refused in a block: {refused:#?}"
        );
        self.pool.inspect_pooled_state(|rest, utxo| {
            let (certs, gov) = rest.sub_states().unwrap_or((&ls.certs, &ls.gov.governance));
            assert_eq!(
                *without_epoch_data(gov),
                *without_epoch_data(&reference.gov.governance),
                "after {after}"
            );
            assert_same_certs(certs, &reference.certs, after);
            let view = utxo.view(&ls.utxo.utxo_set);
            for output in &outputs {
                assert_eq!(
                    dugite_ledger::utxo::UtxoLookup::lookup(&view, output).map(|o| o.value),
                    reference.utxo.utxo_set.lookup(output).map(|o| o.value),
                    "{output:?} after {after}"
                );
            }
        });
    }
}

/// Without what only an epoch boundary reads and the state for a pool does not have.
fn without_epoch_data(gov: &GovernanceState) -> Box<GovernanceState> {
    Box::new(GovernanceState {
        drep_pulsing_state: None,
        future_pparams: dugite_ledger::state::FuturePParams::NoPParamsUpdate,
        last_ratified: vec![],
        last_expired: vec![],
        ..gov.clone()
    })
}

fn sorted<'a, V>(pools: impl IntoIterator<Item = (&'a Hash28, V)>) -> BTreeMap<&'a Hash28, V> {
    pools.into_iter().collect()
}

fn assert_same_certs(kept: &CertSubState, expected: &CertSubState, after: &str) {
    let CertSubState {
        delegations,
        pool_params,
        future_pool_params,
        pending_retirements,
        vrf_key_hashes,
        reward_accounts,
        stake_key_deposits,
        total_stake_key_deposits,
        ..
    } = kept;
    assert_eq!(*delegations, expected.delegations, "after {after}");
    assert_eq!(
        format!("{:?}", sorted(pool_params.iter())),
        format!("{:?}", sorted(expected.pool_params.iter())),
        "after {after}"
    );
    assert_eq!(
        format!("{:?}", sorted(future_pool_params.iter())),
        format!("{:?}", sorted(expected.future_pool_params.iter())),
        "after {after}"
    );
    assert_eq!(
        *pending_retirements, expected.pending_retirements,
        "after {after}"
    );
    assert_eq!(*vrf_key_hashes, expected.vrf_key_hashes, "after {after}");
    assert_eq!(*reward_accounts, expected.reward_accounts, "after {after}");
    assert_eq!(
        *stake_key_deposits, expected.stake_key_deposits,
        "after {after}"
    );
    assert_eq!(
        *total_stake_key_deposits, expected.total_stake_key_deposits,
        "after {after}"
    );
}

const ROLES: u8 = 8;

/// What a context says of every role, of the committee, the VRF keys, the treasury and the
/// proposals.
fn shown(ctx: &ValidationContext) -> impl PartialEq + std::fmt::Debug {
    let vrf = ctx.registered_vrf_keys.as_ref().unwrap();
    let of_a_role = |i| {
        let key = cred(i).to_typed_hash32();
        let accounts = (
            ctx.reward_accounts.as_ref().unwrap().get(&key).copied(),
            ctx.stake_key_deposits.as_ref().unwrap().get(&key).copied(),
            ctx.vote_delegations.as_ref().unwrap().contains(&key),
        );
        let committee = (
            ctx.committee_members.as_ref().map(|m| m.contains(&key)),
            ctx.committee_resigned.as_ref().map(|m| m.contains(&key)),
            ctx.committee_enacted_cold
                .as_ref()
                .map(|m| m.contains(&key)),
            ctx.committee_authorized_hot_keys
                .as_ref()
                .map(|m| m.contains(&key)),
            ctx.committee_authorized_elected_hot_keys
                .as_ref()
                .map(|m| m.contains(&key)),
            ctx.committee_hot_key_by_cold
                .as_ref()
                .map(|m| m.get(&key).copied()),
        );
        (
            accounts,
            ctx.registered_dreps.as_ref().unwrap().contains(&key),
            ctx.drep_registry.as_ref().unwrap().get(&key).cloned(),
            ctx.registered_pools.as_ref().unwrap().contains(&id(i)),
            vrf.occurrences.get(&Hash32::from_bytes([i; 32])).copied(),
            vrf.current_vrf(&id(i)),
            committee,
        )
    };
    let proposals: BTreeMap<_, _> = ctx
        .active_proposals
        .as_ref()
        .unwrap()
        .iter()
        .map(|(id, proposal)| (id.clone(), proposal.clone()))
        .collect();
    (
        (1..=ROLES).map(of_a_role).collect::<Vec<_>>(),
        proposals,
        ctx.current_treasury,
        ctx.current_epoch,
    )
}

/// `txs` in one block on top of `ls`.
fn next_block(ls: &LedgerState, txs: &[Transaction]) -> dugite_primitives::block::Block {
    let (slot, prev) = match ls.tip.point.clone() {
        dugite_primitives::block::Point::Origin => (1, Hash32::ZERO),
        dugite_primitives::block::Point::Specific(slot, hash) => (slot.0 + 1, hash),
    };
    block(slot, ls.tip.block_number.0 + 1, prev, txs)
}

pub(super) fn block(
    slot: u64,
    number: u64,
    prev_hash: Hash32,
    txs: &[Transaction],
) -> dugite_primitives::block::Block {
    use dugite_primitives::block::*;
    use dugite_primitives::time::{BlockNo, SlotNo};
    let ids: Vec<u8> = txs
        .iter()
        .flat_map(|tx| tx.hash.as_bytes().to_vec())
        .collect();
    Block {
        header: BlockHeader {
            header_hash: blake2b_256(&[&slot.to_be_bytes()[..], &ids].concat()),
            prev_hash,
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
            block_number: BlockNo(number),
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
            protocol_version: ProtocolVersion {
                major: 10,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: txs.to_vec(),
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Every case is a tx that the pool's txs make valid or invalid: against the ledger alone the
/// verdict is the other one, which the second half of each case shows on an empty pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submitted_tx_is_judged_in_the_state_the_pool_leaves() {
    // Conway/Rules/Ledger.hs L398: a withdrawal takes the whole balance (`drainAccounts`,
    // L403), so the next one of the same amount is incomplete.
    let n = node();
    n.accepts("a withdrawal", Tx::new(1, &[1]).withdraws(1, REWARD));
    n.refuses(
        "the second withdrawal of a balance",
        Tx::new(2, &[1]).withdraws(1, REWARD),
        "Withdrawals",
    );
    n.accepts("of what is left", Tx::new(3, &[1]).withdraws(1, 0));
    node().accepts("by itself", Tx::new(2, &[1]).withdraws(1, REWARD));

    // Conway/Rules/Deleg.hs L286: a delegation needs the account.
    let delegation = || Tx::new(2, &[5]).certifies(delegates(5, DRep::Abstain));
    let n = node();
    n.refuses("no account", delegation(), "StakeKeyNotRegistered");
    n.accepts("the account", Tx::new(1, &[5]).certifies(registers(5)));
    n.accepts("a delegation of it", delegation());
    // L238 (`checkAccountAlreadyRegistered`): not twice.
    n.refuses(
        "a second registration",
        Tx::new(3, &[5]).certifies(registers(5)),
        "StakeKeyRegistered",
    );
    n.accepts("its end", Tx::new(4, &[5]).certifies(deregisters(5)));
    n.refuses(
        "a delegation after its end",
        Tx::new(5, &[5]).certifies(delegates(5, DRep::NoConfidence)),
        "StakeKeyNotRegistered",
    );

    // Conway/Rules/Deleg.hs L229; GovCert.hs L212 and L241.
    let n = node();
    let to_it =
        |t| Tx::new(t, &[1]).certifies(delegates(1, DRep::KeyHash(cred(6).to_typed_hash32())));
    n.refuses("no such DRep", to_it(2), "DRep");
    n.accepts("a DRep", Tx::new(1, &[6]).certifies(registers_drep(6)));
    n.accepts("a delegation to it", to_it(2));
    n.refuses(
        "the DRep again",
        Tx::new(3, &[6]).certifies(registers_drep(6)),
        "DRepAlreadyRegistered",
    );
    n.accepts("its end", Tx::new(4, &[6]).certifies(retires_drep(6)));
    n.refuses(
        "its end again",
        Tx::new(5, &[6]).certifies(retires_drep(6)),
        "DRepNotRegistered",
    );

    // Shelley/Rules/Pool.hs L308; a pool that is there pays no second deposit (the value rule
    // counts it with the state before the tx).
    let n = node();
    let retirement = |t| {
        Tx::new(t, &[7]).certifies(Certificate::PoolRetirement {
            pool_hash: id(7),
            epoch: 1,
        })
    };
    n.refuses("no such pool", retirement(2), "StakePoolNotRegistered");
    n.accepts("a pool", Tx::new(1, &[7]).registers_pool(7, false));
    n.refuses(
        "the deposit again",
        Tx::new(3, &[7]).registers_pool(7, false),
        "ValueNotConserved",
    );
    n.accepts(
        "its re-registration",
        Tx::new(3, &[7]).registers_pool(7, true),
    );
    n.accepts("its retirement", retirement(2));

    // Conway/Rules/Gov.hs L604-605: a vote needs the voter and the proposal.
    let n = node();
    n.accepts("a DRep", Tx::new(1, &[6]).certifies(registers_drep(6)));
    n.refuses(
        "a vote on nothing",
        Tx::new(3, &[6]).votes(6, Hash32::from_bytes([9; 32])),
        "GovActionsDoNotExist",
    );
    let proposal = n.accepts("a proposal", Tx::new(2, &[]).proposes());
    n.accepts("a vote on it", Tx::new(3, &[6]).votes(6, proposal));
    n.refuses(
        "a vote of nobody",
        Tx::new(4, &[8]).votes(8, proposal),
        "VotersDoNotExist",
    );
}

/// Three txs that share no output, each valid only after the one before it. A block with the
/// first keeps the others; without it they go, in one sweep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chain_by_state_lives_and_leaves_with_its_first_tx() {
    for mined in [true, false] {
        let n = node();
        let a = n.accepts("the account", Tx::new(1, &[5]).certifies(registers(5)));
        let delegation = Tx::new(2, &[5]).certifies(delegates(5, DRep::Abstain));
        let b = n.accepts("its delegation", delegation);
        // A withdrawal needs the delegation (Conway/Rules/Ledger.hs L395).
        let c = n.accepts("its withdrawal", Tx::new(3, &[5]).withdraws(5, 0));
        if mined {
            assert_eq!(n.block_with(&[a]).await, []);
            assert_eq!(n.pool.tx_hashes_ordered(), [b, c]);
        } else {
            n.pool
                .remove_txs_with_reason(&[a], MempoolRemoveReason::Evicted);
            // Before the pool is synced, a submitter is already judged without all three.
            n.refuses(
                "a delegation once the account is gone",
                Tx::new(4, &[5]).certifies(delegates(5, DRep::NoConfidence)),
                "StakeKeyNotRegistered",
            );
            assert_eq!(n.block_with(&[]).await, [b, c]);
        }
        n.assert_state_is_the_pools("the block").await;
    }
}

/// A block takes a part of the pool, and a rollback undoes it: the rest is judged with what the
/// block did once, neither twice (still pooled) nor never.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_with_a_part_of_the_pool_and_its_rollback() {
    let n = node();
    let before = n.validator.ledger.read().await.clone();
    let a = n.accepts("a withdrawal", Tx::new(1, &[1]).withdraws(1, REWARD));
    let b = n.accepts("the account", Tx::new(2, &[5]).certifies(registers(5)));
    let rest = Tx::new(3, &[1]).withdraws(1, 0);
    let c = n.accepts("a withdrawal of nothing", rest);
    let d = n.accepts(
        "a delegation",
        Tx::new(4, &[5]).certifies(delegates(5, DRep::Abstain)),
    );

    // The block is applied and the pool not yet synced: `a` and `b` are in both.
    let mined = [n.pooled(&a), n.pooled(&b)];
    n.apply(&mined).await;
    n.assert_state_is_the_pools("the block, before the sync")
        .await;
    n.refuses(
        "the balance again",
        Tx::new(5, &[1]).withdraws(1, REWARD),
        "Withdrawals",
    );
    assert_eq!(n.sync(&[a, b]).await, []);
    assert_eq!(n.pool.tx_hashes_ordered(), [c, d]);
    n.assert_state_is_the_pools("the sync").await;

    // Undone: the account 1 holds its reward again, and 5 is not there.
    assert_eq!(n.roll_back_to(&before).await, [c, d]);
    n.assert_state_is_the_pools("the rollback").await;
    n.accepts("the balance", Tx::new(6, &[1]).withdraws(1, REWARD));
}

/// A block spends the input of a pooled tx. Until the sync removes that tx, and the one that
/// spends its output, both are still in the pool, and with them that output. Neither counts any
/// more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pooled_tx_whose_input_the_block_spent_counts_no_more() {
    let n = node();
    let a = n.accepts("an account", Tx::new(1, &[5]).certifies(registers(5)));
    let child = Tx::new(2, &[6]).after(&n.pooled(&a));
    let b = n.accepts("another", child.certifies(registers(6)));
    let delegation = |t, i| Tx::new(t, &[i]).certifies(delegates(i, DRep::Abstain));
    let c = n.accepts("a delegation", delegation(3, 5));

    let theirs = Tx::new(1, &[]).bytes();
    let (_, theirs) = super::serve::match_tx(conway(), conway(), &theirs).expect("decodes");
    n.apply(&[theirs]).await;
    for stage in ["before the sync", "after it"] {
        for i in [5, 6] {
            n.refuses(stage, delegation(4, i), "StakeKeyNotRegistered");
        }
        n.assert_state_is_the_pools(stage).await;
        if stage == "before the sync" {
            assert_eq!(n.sync(&[]).await, [a, b, c]);
        }
    }
}

/// The example: A registers the account 5, B delegates it and deregisters 4. Without A, B is
/// refused, also its second certificate, which would apply by itself.
fn an_account_and_a_tx_that_needs_it(n: &Node) -> (Hash32, Hash32) {
    let a = n.accepts("the account", Tx::new(1, &[5]).certifies(registers(5)));
    let both = Tx::new(2, &[5, 4])
        .withdraws(4, REWARD)
        .certifies(delegates(5, DRep::Abstain))
        .certifies(deregisters(4));
    (a, n.accepts("a delegation of it", both))
}

fn delegates_the_other(t: u8) -> Tx {
    Tx::new(t, &[4]).certifies(delegates(4, DRep::NoConfidence))
}

/// A pooled tx that the rules refuse once another has left has no effect on a submitter: it is
/// judged when the state is made anew, not only applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pooled_tx_that_no_longer_applies_has_no_effect_on_a_submitter() {
    let n = node();
    let (a, b) = an_account_and_a_tx_that_needs_it(&n);
    n.refuses(
        "deregistered",
        delegates_the_other(3),
        "StakeKeyNotRegistered",
    );
    n.pool
        .remove_txs_with_reason(&[a], MempoolRemoveReason::Evicted);
    n.assert_state_is_the_pools("the removal").await;
    n.accepts("still registered", delegates_the_other(3));
    assert_eq!(n.sync(&[]).await, [b]);
}

/// The txs of our own block that the ledger refused leave the pool, and what needed them leaves
/// with them, at once (`implRemoveTxsEvenIfValid`, ouroboros-consensus 5.5.0.0
/// `Mempool/Update.hs` L461-499, revalidates what it keeps under the same lock).
#[tokio::test(flavor = "multi_thread")]
async fn what_needed_a_tx_of_a_refused_forged_block_leaves_with_it() {
    let mut h = Harness::new(10).await;
    h.bootstrap(Era::Conway, 10).await;
    fund(&mut *h.node.ledger_state.write().await);
    let mut validator = super::era_history_startup_tests::node_validator(&h);
    validator.mempool = Some(h.node.mempool.clone());
    let n = Node {
        validator,
        pool: h.node.mempool.clone(),
    };
    let (a, _) = an_account_and_a_tx_that_needs_it(&n);
    let other = n.accepts("another", Tx::new(5, &[]).proposes());
    h.node.evict_forged_block_txs(&[a]).await;
    assert_eq!(n.pool.tx_hashes_ordered(), [other]);
    n.accepts("still registered", delegates_the_other(3));
}

/// A tx whose script fails spends its collateral and does nothing else: no certificate, no
/// output but the collateral return (Alonzo/Rules/Utxos.hs `alonzoEvalScriptsTxInvalid`;
/// Conway/Rules/Ledger.hs runs CERTS and GOV for `IsValid True` only).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pooled_tx_whose_script_fails_leaves_only_its_collateral_spent() {
    let n = node();
    let failing = Tx::new(1, &[5]).certifies(registers(5)).fails();
    let a = n.accepts("a tx whose script fails", failing);
    let delegation = |t| Tx::new(t, &[5]).certifies(delegates(5, DRep::Abstain));
    n.refuses("no account", delegation(2), "StakeKeyNotRegistered");
    n.accepts(
        "its collateral return, and the account",
        Tx::new(3, &[5])
            .after(&n.pooled(&a))
            .certifies(registers(5)),
    );
    n.assert_state_is_the_pools("the failing script").await;
    n.accepts("the account is there", delegation(2));
    // The same for the pass over the pool.
    assert_eq!(n.block_with(&[]).await, []);
    n.assert_state_is_the_pools("a block").await;
    n.accepts("the end of it", Tx::new(4, &[5]).certifies(deregisters(5)));
    assert_eq!(n.block_with(&[a]).await, []);
    n.assert_state_is_the_pools("its block").await;
}

/// The pool is re-decoded after a hard fork. Each tx is judged in what the ones before it leave,
/// whether those were re-decoded too or are of the new era already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_re_decoded_at_a_hard_fork_is_judged_in_its_order() {
    let account = |era| match era {
        Era::Babbage => Tx::new(1, &[]).certifies(Certificate::StakeRegistration(cred(5))),
        _ => Tx::new(1, &[5]).certifies(registers(5)),
    };
    let needs_it = || Tx::new(2, &[5]).certifies(Certificate::StakeDeregistration(cred(5)));
    for first in [Some(Era::Babbage), Some(Era::Conway), None] {
        let n = node();
        let pool = |era: Era, mut tx: Tx| {
            tx.era = era;
            let bytes = tx.bytes();
            let tx = decoded(era, &bytes);
            let hash = tx.hash;
            n.pool.add_tx(hash, tx, bytes.len()).expect("pooled");
            hash
        };
        let a = first.map(|era| pool(era, account(era)));
        let b = pool(Era::Babbage, needs_it());
        {
            let _window = n.pool.begin_sync().await;
            let ls = n.validator.ledger.read().await;
            let slot = mempool_slot(&ls.tip.point).0;
            let evicted =
                sync_pool(&n.pool, &ls, ls.era, slot, &n.validator.slot_config, false).len();
            assert_eq!(evicted, usize::from(first.is_none()), "{first:?}");
        }
        let left: Vec<_> = a.into_iter().chain(first.map(|_| b)).collect();
        assert_eq!(n.pool.tx_hashes_ordered(), left, "{first:?}");
        assert!(left.iter().all(|h| n.pooled(h).era == Era::Conway));
        assert_eq!(n.sync(&[]).await, [], "{first:?}");
        n.assert_state_is_the_pools("the re-decode").await;
    }
}

/// What a submitter can cause: his own tx, once, if it enters the pool. Refused txs apply
/// nothing, and neither a sync nor its tip makes the next submitter apply the pool again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submission_applies_no_pooled_tx_a_second_time() {
    let n = node();
    let applied = || n.pool.applied_to_pooled_state();
    let refused = |t| {
        n.refuses(
            "too much",
            Tx::new(t, &[1]).withdraws(1, REWARD + 1),
            "Withdrawals",
        )
    };
    const POOLED: u8 = 20;
    for t in 0..POOLED {
        // Registered and deregistered in turn.
        let tx = Tx::new(t, &[5]);
        n.accepts(
            "a tx",
            match t % 2 {
                0 => tx.certifies(registers(5)),
                _ => tx.certifies(deregisters(5)),
            },
        );
    }
    // The last one is applied for the tx after it.
    assert_eq!(applied(), u64::from(POOLED) - 1);
    for t in 100..150 {
        refused(t);
    }
    assert_eq!(applied(), u64::from(POOLED));

    // The sync judges every tx anyway and leaves its state.
    let first = n.pool.tx_hashes_ordered()[..2].to_vec();
    n.block_with(&first).await;
    for t in 100..150 {
        refused(t);
    }
    assert_eq!(applied(), u64::from(POOLED));

    // The node removes one outside of a sync, and applies a block it has not synced yet: once
    // each, however many submit.
    let last = *n.pool.tx_hashes_ordered().last().unwrap();
    n.pool
        .remove_txs_with_reason(&[last], MempoolRemoveReason::Evicted);
    let left = n.pool.len() as u64;
    for t in 100..150 {
        refused(t);
    }
    assert_eq!(applied(), u64::from(POOLED) + left);
    n.apply(&[]).await;
    for t in 100..150 {
        refused(t);
    }
    assert_eq!(applied(), u64::from(POOLED) + 2 * left);
}

/// The rules run once for a submission: a tx that was just admitted is not judged again when it
/// is applied to the state, unless that state is another one by then or lacks a pooled tx.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admitted_tx_is_not_judged_again_for_the_next_one() {
    let n = node();
    let counts = || {
        (
            n.pool.applied_to_pooled_state(),
            n.pool.judged_for_pooled_state(),
        )
    };
    n.accepts("registers", Tx::new(0, &[5]).certifies(registers(5)));
    n.accepts("deregisters", Tx::new(1, &[5]).certifies(deregisters(5)));
    assert_eq!(counts(), (1, 0));
    // A client's question between two submissions changes nothing, whatever the answer.
    assert!(n.evaluates(Tx::new(2, &[5]).certifies(registers(5))));
    assert!(!n.evaluates(Tx::new(2, &[5]).certifies(deregisters(5))));
    n.refuses(
        "a refused tx",
        Tx::new(3, &[5]).certifies(deregisters(5)),
        "",
    );
    let third = n.accepts("registers", Tx::new(2, &[5]).certifies(registers(5)));
    // Asked by a client after it was admitted.
    assert!(!n.evaluates(Tx::new(3, &[5]).certifies(registers(5))));
    assert_eq!(counts(), (3, 0));
    n.assert_state_is_the_pools("three admissions").await;

    // Another ledger: every tx is judged on it, the last one as well.
    n.accepts("withdraws", Tx::new(4, &[1]).withdraws(1, REWARD));
    n.apply(&[]).await;
    assert!(n.evaluates(Tx::new(5, &[5]).certifies(deregisters(5))));
    assert_eq!(counts(), (7, 4));

    // A tx that was in the pool before is not taken for the one just admitted.
    let next = n.accepts("deregisters", Tx::new(5, &[5]).certifies(deregisters(5)));
    n.pool
        .remove_txs_with_reason(&[third], MempoolRemoveReason::Evicted);
    assert!(!n.evaluates(Tx::new(6, &[5]).certifies(deregisters(5))));
    let (_, judged) = counts();
    assert_eq!(judged, 8, "all four that are left");
    assert!(n.pool.contains(&next));
    n.assert_state_is_the_pools("a removal").await;

    // One is judged and does not get in; what comes in its place was judged by nobody.
    let n = node();
    let judged_only = Tx::new(7, &[2]).withdraws(2, REWARD).bytes();
    n.validator
        .validate_tx_for_mempool(conway(), &judged_only)
        .expect("valid");
    let bytes = Tx::new(8, &[1]).withdraws(1, REWARD).bytes();
    let unjudged = decoded(Era::Conway, &bytes);
    n.pool
        .add_tx(unjudged.hash, unjudged, bytes.len())
        .expect("there is room");
    assert!(n.evaluates(Tx::new(9, &[3]).withdraws(3, REWARD)));
    assert_eq!(n.pool.judged_for_pooled_state(), 1);
}

/// While the state lacks a pooled tx, the UTxO that a submission is judged in has that tx's
/// outputs: then a tx is judged again before it is applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tx_admitted_over_a_state_that_lacks_a_pooled_tx_is_judged_again() {
    let n = node();
    let parent = n.accepts("withdraws", Tx::new(0, &[1]).withdraws(1, REWARD));
    let parent = n.pooled(&parent);
    // A block withdraws from the account, so the pooled one is no longer valid. No sync yet.
    let other = decoded(Era::Conway, &Tx::new(1, &[1]).withdraws(1, REWARD).bytes());
    n.apply(&[other]).await;
    let child = Tx::new(2, &[]).after(&parent);
    let child = n.accepts("spends its output", child);
    let judged = n.pool.judged_for_pooled_state();
    assert!(n.evaluates(Tx::new(3, &[])));
    assert_eq!(n.pool.judged_for_pooled_state(), judged + 1);
    // The sync takes both.
    let gone = n.sync(&[]).await;
    assert_eq!(gone, [parent.hash, child]);
    n.assert_state_is_the_pools("the sync").await;
}

/// Whatever happens to the pool and the ledger, and in whichever order, the state kept for
/// submitters is the one the pool leaves when applied from the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kept_state_is_always_that_of_the_whole_pool() {
    let (mut admitted, mut failing, mut refused, mut removed) = (0, 0, 0, 0);
    for seed in 1..=24u64 {
        let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut below = move |n: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % n
        };
        let n = node();
        let mut earlier = vec![n.validator.ledger.read().await.clone()];
        let mut proposal = Hash32::from_bytes([9; 32]);
        for step in 0..120 {
            let t = below(256) as u8;
            let i = 1 + below(u64::from(ROLES)) as u8;
            let what = below(20);
            match what {
                0..=13 => {
                    // Another role than `i`, sometimes: a hot key, a VRF key.
                    let j = 1 + below(u64::from(ROLES)) as u8;
                    let mut tx = Tx::new(t, &[i, j]);
                    let pooled = n.pool.tx_hashes_ordered();
                    if let Some(parent) = pooled.get(below(12) as usize) {
                        tx = tx.after(&n.pooled(parent));
                    }
                    let tx = match what {
                        0 => tx.certifies(registers(i)),
                        1 => tx.certifies(deregisters(i)),
                        2 => tx.certifies(delegates(i, DRep::Abstain)),
                        3 => tx.certifies(registers_drep(i)),
                        4 => tx.certifies(retires_drep(i)),
                        5 => tx.withdraws(i, REWARD),
                        6 => tx.withdraws(i, 0),
                        7 => tx.registers_pool_with(i, j, below(2) == 0),
                        8 => tx.proposes(),
                        9 => tx.certifies(authorises(i, j)),
                        10 => tx.certifies(resigns(i)),
                        11 => tx.votes_as(Voter::ConstitutionalCommittee(cred(i)), proposal),
                        // Two effects, the first of them on a tx that may leave.
                        12 => tx
                            .certifies(delegates(i, DRep::Abstain))
                            .certifies(deregisters(j)),
                        _ => tx.votes(i, proposal),
                    };
                    let fails = below(8) == 0;
                    let tx = if fails { tx.fails() } else { tx };
                    match n.submit(tx) {
                        Ok(hash) => {
                            admitted += 1;
                            failing += usize::from(fails);
                            if what == 8 {
                                proposal = hash;
                            }
                        }
                        Err(_) => refused += 1,
                    }
                }
                // The node takes one out.
                14 => {
                    let pooled = n.pool.tx_hashes_ordered();
                    if let Some(hash) = pooled.get(below(4) as usize) {
                        n.pool
                            .remove_txs_with_reason(&[*hash], MempoolRemoveReason::Evicted);
                    }
                }
                // A block with the first txs of the pool; sometimes a submitter is faster than
                // the sync.
                15..=17 => {
                    let pooled = n.pool.tx_hashes_ordered();
                    let mined = &pooled[..pooled.len().min(below(4) as usize)];
                    earlier.push(n.validator.ledger.read().await.clone());
                    let txs: Vec<_> = mined.iter().map(|h| n.pooled(h)).collect();
                    n.apply(&txs).await;
                    if below(2) == 0 {
                        n.assert_state_is_the_pools("a block, before its sync")
                            .await;
                    }
                    removed += n.sync(mined).await.len();
                }
                18 => {
                    let to = below(earlier.len() as u64) as usize;
                    removed += n.roll_back_to(&earlier[to]).await.len();
                    earlier.truncate(to + 1);
                }
                _ => n.pool.forget_pooled_state(),
            }
            if below(3) == 0 {
                n.assert_state_is_the_pools(&format!("seed {seed}, step {step}: {what}"))
                    .await;
            }
        }
    }
    // The run did all of it.
    assert!(admitted > 100, "{admitted} admitted");
    assert!(failing > 20, "{failing} with a failing script");
    assert!(refused > 100, "{refused} refused");
    assert!(removed > 10, "{removed} removed by a sync");
}
