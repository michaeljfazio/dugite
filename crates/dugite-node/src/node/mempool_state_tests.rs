//! A submitted tx is judged in the state that the pooled txs leave, not in the ledger's alone:
//! accounts, DReps, pools and proposals as well as outputs.
//!
//! The reference is cardano-node 11.2.4: `validateNewTransaction` applies the tx to
//! `isLedgerState` (ouroboros-consensus `Mempool/Impl/Common.hs` L385-399), which the rules of
//! cardano-ledger have moved on with every pooled tx (`prependMempoolDiffs isLedgerState st'`).
//! What each rule then finds is cited at its case.

use super::forge_snapshot::{pool_base, revalidate_pool_after_rollback, sweep_pool_after_block};
use super::mempool_chain_tests::{conway, key, out, setup, FEE};
use super::serve::{admit_n2c_tx, LedgerTxValidator};
use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::state::block_sequence::BlockSequence;
use dugite_ledger::state::BlockValidationMode;
use dugite_ledger::utxo::CompositeUtxoView;
use dugite_ledger::validation::{Contains, ValidationContext};
use dugite_ledger::LedgerState;
use dugite_mempool::{Mempool, MempoolRemoveReason};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28, Hash32};
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;
use std::collections::{BTreeMap, HashSet};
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
        }
    }

    /// It spends the output of `parent` instead.
    fn after(mut self, parent: &Transaction) -> Self {
        self.input = TransactionInput {
            transaction_id: parent.hash,
            index: 0,
        };
        self.coin = parent.body.outputs[0].value.coin.0;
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
            Certificate::ConwayStakeDeregistration { refund, .. }
            | Certificate::UnregDRep { refund, .. } => self.gains += refund.0,
            _ => {}
        }
        self.body.certificates.push(cert);
        self
    }

    /// The first registration of a pool, which pays the deposit; `again` pays none.
    fn registers_pool(mut self, i: u8, again: bool) -> Self {
        if !again {
            self.spends += POOL_DEPOSIT;
        }
        self.certifies(Certificate::PoolRegistration(PoolParams {
            operator: id(i),
            vrf_keyhash: Hash32::from_bytes([i; 32]),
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

    fn votes(mut self, i: u8, proposal: Hash32) -> Self {
        let action = GovActionId {
            transaction_id: proposal,
            action_index: 0,
        };
        let vote = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let ballot = BTreeMap::from([(action, vote)]);
        self.body
            .voting_procedures
            .insert(Voter::DRep(cred(i)), ballot);
        self
    }

    fn bytes(self) -> Vec<u8> {
        let owner = key();
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.era = Era::Conway;
        tx.body = self.body;
        tx.body.fee = Lovelace(FEE);
        tx.body.inputs = vec![self.input];
        let left = self.coin - FEE + self.gains - self.spends;
        tx.body.outputs = vec![out(&owner, left)];
        let hash = blake2b_256(&dugite_serialization::encode_transaction_body(&tx.body));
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
/// 1 to 4, delegated to the DRep that abstains.
fn node() -> Node {
    let (validator, pool, ..) = setup(&key());
    {
        let mut ls = validator.ledger.try_write().expect("nobody else");
        ls.era = Era::Conway;
        for n in 0..=0xFF {
            ls.utxo.utxo_set.insert(funding(n), out(&key(), COIN));
        }
        for i in 1..=4 {
            let account = cred(i).to_typed_hash32();
            ls.certs.reward_accounts.insert(account, Lovelace(REWARD));
            ls.certs.stake_key_deposits.insert(account, KEY_DEPOSIT.0);
            ls.certs.total_stake_key_deposits += KEY_DEPOSIT.0;
            let gov = Arc::make_mut(&mut ls.gov.governance);
            gov.vote_delegations.insert(account, DRep::Abstain);
        }
    }
    Node { validator, pool }
}

impl Node {
    fn submit(&self, tx: Tx) -> Result<Hash32, String> {
        let bytes = tx.bytes();
        // The node judges, then inserts.
        dugite_network::TxValidator::validate_tx(&self.validator, conway(), &bytes)
            .map_err(|e| format!("{e:?}"))?;
        admit_n2c_tx(
            &self.validator,
            &self.pool,
            conway(),
            &bytes,
            Default::default(),
        )
        .map_err(|e| format!("{e:?}"))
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
        let (slot, prev) = match ls.tip.point.clone() {
            dugite_primitives::block::Point::Origin => (1, Hash32::ZERO),
            dugite_primitives::block::Point::Specific(slot, hash) => (slot.0 + 1, hash),
        };
        let block = block(slot, ls.tip.block_number.0 + 1, prev, txs);
        ls.apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("the block applies");
    }

    /// The sync after a block with the txs `mined`.
    async fn sync(&self, mined: &[Hash32]) -> Vec<Hash32> {
        let _window = self.pool.begin_sync().await;
        self.pool
            .remove_txs_with_reason(mined, MempoolRemoveReason::Mined);
        let ls = self.validator.ledger.read().await;
        let slot = super::forge_snapshot::mempool_slot(&ls.tip.point).0;
        sweep_pool_after_block(&self.pool, &ls, slot, &self.validator.slot_config, false)
    }

    async fn block_with(&self, mined: &[Hash32]) -> Vec<Hash32> {
        let txs: Vec<_> = mined.iter().map(|h| self.pooled(h)).collect();
        self.apply(&txs).await;
        self.sync(mined).await
    }

    async fn roll_back_to(&self, ledger: &LedgerState) -> Vec<Hash32> {
        *self.validator.ledger.write().await = ledger.clone();
        let window = self.pool.begin_sync().await;
        let ls = self.validator.ledger.read().await;
        let slot = super::forge_snapshot::mempool_slot(&ls.tip.point).0;
        let config = &self.validator.slot_config;
        revalidate_pool_after_rollback(&self.pool, &window, &ls, ls.era, slot, config, false)
    }

    fn pooled(&self, hash: &Hash32) -> Transaction {
        self.pool.get_tx(hash).expect("pooled")
    }

    /// The state admission judges in is that of the ledger with the pool applied to it in order,
    /// tx by tx from the first.
    async fn assert_state_is_the_pools(&self, after: &str) {
        let ls = self.validator.ledger.read().await;
        let base = pool_base(
            &ls,
            ls.era,
            super::forge_snapshot::mempool_slot(&ls.tip.point).0,
        );
        // It names every account, so that the state is exact for each.
        let mut probe = Transaction::empty_with_hash(Hash32::ZERO);
        probe.era = Era::Conway;
        probe.body.withdrawals = (1..=ROLES).map(|i| (account(i), Lovelace(0))).collect();
        let kept = self
            .pool
            .context_after_pool(base, &ls.utxo.utxo_set, &probe);

        // The reference: a tx applies if its input is there and nobody before it has spent it.
        let view = CompositeUtxoView::new(&ls.utxo.utxo_set, self.pool.virtual_utxo_snapshot());
        let mut made: HashSet<TransactionInput> = HashSet::new();
        let mut fold = BlockSequence::new(base.ledger, base.params, base.slot);
        for hash in self.pool.tx_hashes_ordered() {
            let tx = self.pooled(&hash);
            let input = &tx.body.inputs[0];
            let there = ls.utxo.utxo_set.contains(input) || made.contains(input);
            if there && fold.accept(&tx, &view).is_ok() {
                made.insert(TransactionInput {
                    transaction_id: hash,
                    index: 0,
                });
            }
        }
        assert_eq!(shown(&kept), shown(&fold.context(&probe)), "after {after}");
    }
}

const ROLES: u8 = 8;

/// What a context says of every role, and of the proposals.
fn shown(ctx: &ValidationContext) -> impl PartialEq + std::fmt::Debug {
    let of_a_role = |i| {
        let key = cred(i).to_typed_hash32();
        (
            ctx.reward_accounts.as_ref().unwrap().get(&key).copied(),
            ctx.stake_key_deposits.as_ref().unwrap().get(&key).copied(),
            ctx.vote_delegations.as_ref().unwrap().contains(&key),
            ctx.registered_dreps.as_ref().unwrap().contains(&key),
            ctx.registered_pools.as_ref().unwrap().contains(&id(i)),
        )
    };
    let mut proposals: Vec<_> = ctx.active_proposals.as_ref().unwrap().keys().collect();
    proposals.sort();
    (
        (1..=ROLES).map(of_a_role).collect::<Vec<_>>(),
        format!("{proposals:?}"),
    )
}

fn block(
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
            prev_nonce: None,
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

/// Whatever happens to the pool and the ledger, and in whichever order, the state kept for
/// submitters is the one the pool leaves when applied from the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kept_state_is_always_that_of_the_whole_pool() {
    let (mut admitted, mut refused, mut removed) = (0, 0, 0);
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
        for step in 0..60 {
            let t = below(256) as u8;
            let i = 1 + below(u64::from(ROLES)) as u8;
            let what = below(16);
            match what {
                0..=9 => {
                    let mut tx = Tx::new(t, &[i]);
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
                        7 => tx.registers_pool(i, below(2) == 0),
                        8 => tx.proposes(),
                        _ => tx.votes(i, proposal),
                    };
                    match n.submit(tx) {
                        Ok(hash) => {
                            admitted += 1;
                            if what == 8 {
                                proposal = hash;
                            }
                        }
                        Err(_) => refused += 1,
                    }
                }
                // The node takes one out.
                10 => {
                    let pooled = n.pool.tx_hashes_ordered();
                    if let Some(hash) = pooled.get(below(8) as usize) {
                        n.pool
                            .remove_txs_with_reason(&[*hash], MempoolRemoveReason::Evicted);
                    }
                }
                // A block with the first txs of the pool; sometimes a submitter is faster than
                // the sync.
                11..=13 => {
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
                14 => {
                    let to = below(earlier.len() as u64) as usize;
                    removed += n.roll_back_to(&earlier[to]).await.len();
                    earlier.truncate(to + 1);
                }
                _ => n.pool.forget_pooled_state(),
            }
            if below(2) == 0 {
                n.assert_state_is_the_pools(&format!("seed {seed}, step {step}: {what}"))
                    .await;
            }
        }
    }
    // The run did all of it.
    assert!(admitted > 100, "{admitted} admitted");
    assert!(refused > 100, "{refused} refused");
    assert!(removed > 10, "{removed} removed by a sync");
}
