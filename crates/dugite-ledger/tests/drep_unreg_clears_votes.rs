//! A DRep that unregisters loses its votes on every proposal, in the same transaction.
//!
//! cardano-ledger rev 95b369053fd3, `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Gov.hs`
//! L610-626, the end of `govTransition`:
//!
//! ```haskell
//! let !updatedProposalStates =
//!       let addVoterVote ps (voter, vote, gas) = proposalsAddVote voter vote (gasId gas) ps
//!        in cleanupProposalVotes $ F.foldl' addVoterVote proposals knownVotesWithCast
//!     unregisteredDReps =
//!       let collectRemovals drepCreds = \case
//!             UnRegDRepTxCert drepCred _ -> Set.insert drepCred drepCreds
//!             _ -> drepCreds
//!        in F.foldl' collectRemovals mempty gsCertificates
//!     cleanupProposalVotes
//!       | Set.null unregisteredDReps = id
//!       | otherwise =
//!           let cleanupVoters gas = gas & gasDRepVotesL %~ (`Map.withoutKeys` unregisteredDReps)
//!            in mapProposals cleanupVoters
//! ```
//!
//! So the removal happens in the GOV rule of the transaction that carries the unregistration
//! certificate, after that transaction's own votes are added (a vote cast in the same
//! transaction goes too), and it covers every proposal. `Conway/Rules/GovCert.hs` L234-253
//! (`ConwayUnRegDRep`) itself only deletes the DRep and clears its delegations.
//!
//! Driven through `LedgerState::apply_block`; the ratification tally reads
//! `GovernanceState::votes_by_action`, which is what is asserted.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, Certificate, GovAction, GovActionId, OutputDatum, ProposalProcedure, Transaction,
    TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet, Vote, Voter,
    VotingProcedure,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::BTreeMap;

const FEE: u64 = 1_000_000;
const FUND: u64 = 1_000_000_000_000;

fn txin(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

fn out(coin: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0x01; 28])),
        }),
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn tx(hash_tag: u8, input: TransactionInput) -> Transaction {
    Transaction {
        era: Era::Conway,
        hash: Hash32::from_bytes([hash_tag; 32]),
        body: TransactionBody {
            inputs: vec![input],
            outputs: vec![out(FUND - FEE)],
            fee: Lovelace(FEE),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: BTreeMap::new(),
            guards: vec![],
        },
        witness_set: TransactionWitnessSet {
            vkey_witnesses: vec![],
            native_scripts: vec![],
            bootstrap_witnesses: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            plutus_data: vec![],
            redeemers: vec![],
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

fn block_of(txs: Vec<Transaction>, pv: u64) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1u8; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(1),
            slot: SlotNo(1),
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
                major: pv,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: txs,
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn drep(tag: u8) -> Credential {
    Credential::VerificationKey(Hash28::from_bytes([tag; 28]))
}

fn reg(c: &Credential, deposit: u64) -> Certificate {
    Certificate::RegDRep {
        credential: c.clone(),
        deposit: Lovelace(deposit),
        anchor: None,
    }
}

fn unreg(c: &Credential, refund: u64) -> Certificate {
    Certificate::UnregDRep {
        credential: c.clone(),
        refund: Lovelace(refund),
    }
}

fn vote_tx(t: &mut Transaction, who: &Credential, action: &GovActionId, vote: Vote) {
    let mut m = BTreeMap::new();
    m.insert(action.clone(), VotingProcedure { vote, anchor: None });
    t.body.voting_procedures.insert(Voter::DRep(who.clone()), m);
}

fn info_proposal() -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0xe1; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    }
}

struct Chain {
    ledger: LedgerState,
    pv: u64,
    blocks: u64,
}

impl Chain {
    fn new(pv: u64) -> Self {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv;
        let mut ledger = LedgerState::new(params.clone());
        ledger.era = Era::Conway;
        ledger.epochs.protocol_params = params;
        for tag in 0xA0..0xB0 {
            ledger.utxo.utxo_set.insert(txin(tag), out(FUND));
        }
        Self {
            ledger,
            pv,
            blocks: 0,
        }
    }

    fn apply(&mut self, txs: Vec<Transaction>) {
        // `ApplyOnly` is the replay mode and runs the same transaction rules; the block must still
        // connect to the ledger tip.
        self.blocks += 1;
        let mut block = block_of(txs, self.pv);
        block.header.block_number = BlockNo(self.blocks);
        block.header.slot = SlotNo(self.blocks);
        block.header.header_hash = Hash32::from_bytes([self.blocks as u8; 32]);
        if let Some(tip) = self.ledger.tip.point.hash() {
            block.header.prev_hash = *tip;
        }
        self.ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("block applies");
    }

    fn votes(&self, action: &GovActionId) -> Vec<(Voter, Vote)> {
        self.ledger
            .gov
            .governance
            .votes_by_action
            .get(action)
            .map(|m| m.iter().map(|(v, p)| (v.clone(), p.vote.clone())).collect())
            .unwrap_or_default()
    }
}

fn setup(pv: u64) -> (Chain, GovActionId, Credential, Credential) {
    let mut c = Chain::new(pv);
    let deposit = c.ledger.epochs.protocol_params.drep_deposit.0;
    let (a, b) = (drep(0xD1), drep(0xD2));
    // Block 1: both DReps register and a proposal is submitted.
    let mut t1 = tx(0x11, txin(0xA0));
    t1.body.certificates = vec![reg(&a, deposit), reg(&b, deposit)];
    t1.body.proposal_procedures = vec![info_proposal()];
    let action = GovActionId {
        transaction_id: t1.hash,
        action_index: 0,
    };
    // Block 1 also carries both DReps' votes.
    let mut t2 = tx(0x12, txin(0xA1));
    vote_tx(&mut t2, &a, &action, Vote::No);
    t2.body.voting_procedures.insert(
        Voter::DRep(b.clone()),
        [(
            action.clone(),
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        )]
        .into_iter()
        .collect(),
    );
    c.apply(vec![t1, t2]);
    assert_eq!(c.votes(&action).len(), 2, "both DReps' votes are recorded");
    (c, action, a, b)
}

/// The vector `LEDGER/test_5889` shape: a DRep votes, a later transaction unregisters it, and
/// its vote is gone; the other DRep's vote stays.
#[test]
fn unregistering_a_drep_removes_its_votes_from_every_proposal() {
    for pv in [9u64, 10] {
        let (mut c, action, a, b) = setup(pv);
        let deposit = c.ledger.epochs.protocol_params.drep_deposit.0;
        let mut t3 = tx(0x13, txin(0xA2));
        t3.body.certificates = vec![unreg(&a, deposit)];
        c.apply(vec![t3]);
        let votes = c.votes(&action);
        assert_eq!(
            votes,
            vec![(Voter::DRep(b.clone()), Vote::Yes)],
            "pv{pv}: only the registered DRep's vote remains"
        );
        assert!(
            !c.ledger
                .gov
                .governance
                .dreps
                .contains_key(&a.to_typed_hash32()),
            "pv{pv}: the DRep itself is unregistered"
        );
    }
}

/// `cleanupProposalVotes` runs AFTER the transaction's own votes are added, so a vote cast in
/// the same transaction as the unregistration is dropped as well.
///
/// This exact shape (`[UnRegDRep a]` + a vote by `a`) is reachable only under `ApplyOnly`: under
/// full validation GOV rejects it with `VotersDoNotExist`, because `knownDReps` is read from
/// `certStateAfterCERTS` (see `full_validation::unreg_alone_plus_a_vote_is_voters_do_not_exist`).
/// The on-chain shape of the same ordering is `[UnRegDRep a, RegDRep a]` + a vote by `a`
/// (`full_validation::unreg_then_reg_with_a_vote_drops_the_vote_and_keeps_the_drep`).
#[test]
fn a_vote_cast_in_the_unregistering_transaction_is_dropped_too() {
    let (mut c, action, a, b) = setup(10);
    let deposit = c.ledger.epochs.protocol_params.drep_deposit.0;
    let mut t3 = tx(0x13, txin(0xA2));
    // `a` re-votes (Yes, replacing its No) and unregisters in the same transaction.
    vote_tx(&mut t3, &a, &action, Vote::Yes);
    t3.body.certificates = vec![unreg(&a, deposit)];
    c.apply(vec![t3]);
    assert_eq!(c.votes(&action), vec![(Voter::DRep(b), Vote::Yes)]);
}

/// The removal covers every proposal, not only the ones the DRep voted on in this block.
#[test]
fn the_removal_covers_every_proposal() {
    let (mut c, action1, a, b) = setup(10);
    let deposit = c.ledger.epochs.protocol_params.drep_deposit.0;
    // A second proposal that both DReps vote on.
    let mut t3 = tx(0x13, txin(0xA2));
    t3.body.proposal_procedures = vec![info_proposal()];
    let action2 = GovActionId {
        transaction_id: t3.hash,
        action_index: 0,
    };
    let mut t4 = tx(0x14, txin(0xA3));
    vote_tx(&mut t4, &a, &action2, Vote::Abstain);
    c.apply(vec![t3, t4]);
    assert_eq!(c.votes(&action2).len(), 1);
    let mut t5 = tx(0x15, txin(0xA4));
    t5.body.certificates = vec![unreg(&a, deposit)];
    c.apply(vec![t5]);
    assert_eq!(c.votes(&action1), vec![(Voter::DRep(b), Vote::Yes)]);
    assert!(c.votes(&action2).is_empty(), "the second proposal too");
}

/// Control: with no unregistration every vote stays, so the removals above are the rule's
/// doing and not a side effect of how the fixture applies.
#[test]
fn control_without_an_unregistration_every_vote_stays() {
    let (mut c, action, _a, _b) = setup(10);
    let t3 = tx(0x13, txin(0xA2));
    c.apply(vec![t3]);
    assert_eq!(c.votes(&action).len(), 2);
}

/// The same rule under full validation (`BlockValidationMode::ValidateAll`, what a block from a
/// peer is applied with), with signed transactions that Haskell accepts.
///
/// Which shapes are valid comes from GOV's environment. `Conway/Rules/Ledger.hs` L405-428 (rev
/// 95b369053fd3) runs CERTS first and hands GOV the state after it:
///
/// ```haskell
/// certStateAfterCERTS <-
///   trans @(EraRule "CERTS" era) $ TRC (CertsEnv pp curEpochNo committee committeeProposals, certState', ...)
/// ...
/// proposalsState <- trans @(EraRule "GOV" era) $ TRC (GovEnv (txIdTxBody txBody) curEpochNo pp ... certStateAfterCERTS ...
/// ```
///
/// and `Conway/Rules/Gov.hs` takes the known DReps from that state and rejects a vote by any
/// other DRep:
///
/// ```haskell
/// 468  certVState = certState ^. certVStateL
/// 472  knownDReps = vsDReps certVState
/// 595  DRepVoter cred -> DRepVoter <$> internMap cred knownDReps
/// 604  failOnNonEmpty unknownVoters (injectFailure . VotersDoNotExist)
/// ```
///
/// So `[UnRegDRep a]` + a vote by `a` fails with `VotersDoNotExist` (`a` is gone after CERTS),
/// while `[UnRegDRep a, RegDRep a]` + a vote by `a` is valid (`a` is registered again after
/// CERTS). In the valid one, `unregisteredDReps` (L614-618) still collects `a` from
/// `gsCertificates` whatever the order, and `cleanupProposalVotes` (L619-625) runs on the
/// proposals AFTER this tx's votes are added (L611-613), so both `a`'s earlier vote and the one
/// this tx casts are removed, and `a` stays registered with no vote.
mod full_validation {
    use super::*;
    use dugite_ledger::ledger_seq::LedgerSeq;
    use dugite_ledger::utxo::UtxoSet;
    use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
    use dugite_primitives::transaction::VKeyWitness;

    const GOV_DEPOSIT: u64 = 1_000_000;
    const DREP_DEPOSIT: u64 = 3_000_000;
    const FEE: u64 = 1_000_000;
    const INPUT_AMOUNT: u64 = 100_000_000;

    struct Signer {
        sk: dugite_crypto::keys::PaymentSigningKey,
    }

    impl Signer {
        fn new(seed: u8) -> Self {
            Self {
                sk: dugite_crypto::keys::PaymentSigningKey::from_bytes(&[seed; 32]).unwrap(),
            }
        }
        fn cred(&self) -> Credential {
            Credential::VerificationKey(self.sk.verification_key().hash())
        }
        fn reward_addr(&self) -> Vec<u8> {
            let mut a = vec![0xe0];
            a.extend_from_slice(self.sk.verification_key().hash().as_bytes());
            a
        }
        fn witness(&self, tx_hash: &Hash32) -> VKeyWitness {
            VKeyWitness {
                vkey: self.sk.verification_key().to_bytes().to_vec(),
                signature: self.sk.sign(tx_hash.as_bytes()),
            }
        }
    }

    /// The key that owns every seed input and every change output. Each transaction carries
    /// its witness (see [`build`]), so the seed inputs are spent by a real key-hash address.
    fn funder() -> Signer {
        Signer::new(0x64)
    }

    fn funded_out(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: funder().cred(),
            }),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    fn seed(tag: u8) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([tag; 32]),
            index: 0,
        }
    }

    /// One signed transaction spending its own seed input. `net_deposit` is the certificate
    /// deposits minus refunds; proposal deposits are added here.
    struct TxSpec<'a> {
        tag: u8,
        certs: Vec<Certificate>,
        proposals: Vec<ProposalProcedure>,
        votes: Vec<(&'a Signer, GovActionId, Vote)>,
        net_deposit: i64,
        signers: Vec<&'a Signer>,
    }

    fn build(spec: TxSpec<'_>) -> Transaction {
        let hash = Hash32::from_bytes([spec.tag; 32]);
        let total = spec.net_deposit + (spec.proposals.len() as u64 * GOV_DEPOSIT) as i64;
        let mut voting_procedures = BTreeMap::new();
        for (who, action, vote) in spec.votes {
            voting_procedures
                .entry(Voter::DRep(who.cred()))
                .or_insert_with(BTreeMap::new)
                .insert(action, VotingProcedure { vote, anchor: None });
        }
        Transaction {
            era: Era::Conway,
            hash,
            body: TransactionBody {
                inputs: vec![seed(spec.tag)],
                outputs: vec![funded_out(
                    (INPUT_AMOUNT as i64 - FEE as i64 - total) as u64,
                )],
                fee: Lovelace(FEE),
                certificates: spec.certs,
                proposal_procedures: spec.proposals,
                voting_procedures,
                ..Default::default()
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: std::iter::once(funder().witness(&hash))
                    .chain(spec.signers.iter().map(|s| s.witness(&hash)))
                    .collect(),
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    fn reg(s: &Signer) -> Certificate {
        Certificate::RegDRep {
            credential: s.cred(),
            deposit: Lovelace(DREP_DEPOSIT),
            anchor: None,
        }
    }

    fn unreg(s: &Signer) -> Certificate {
        Certificate::UnregDRep {
            credential: s.cred(),
            refund: Lovelace(DREP_DEPOSIT),
        }
    }

    /// The seed inputs every test may spend, one per transaction tag.
    const TAGS: std::ops::Range<u8> = 0x30..0x40;

    struct Fixture {
        ledger: LedgerState,
        a: Signer,
        b: Signer,
        r: Signer,
        action: GovActionId,
        blocks: u64,
    }

    impl Fixture {
        /// The setup applied: see [`Self::apply_setup`].
        fn new() -> Self {
            let mut f = Self::new_unapplied();
            f.apply_setup(None);
            f
        }

        /// PV10 (votes by DReps are allowed outside bootstrap): the ledger before any block.
        fn new_unapplied() -> Self {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = 10;
            params.gov_action_deposit = Lovelace(GOV_DEPOSIT);
            params.drep_deposit = Lovelace(DREP_DEPOSIT);
            let mut ledger = LedgerState::new(params.clone());
            ledger.era = Era::Conway;
            ledger.epochs.protocol_params = params;
            ledger.epoch_length = 100;
            for tag in TAGS {
                ledger
                    .utxo
                    .utxo_set
                    .insert(seed(tag), funded_out(INPUT_AMOUNT));
            }
            let (a, b, r) = (Signer::new(0x61), Signer::new(0x62), Signer::new(0x63));
            // The proposal's return account must be registered (PV >= 10).
            ledger
                .certs
                .reward_accounts
                .insert(r.cred().to_typed_hash32(), Lovelace(0));
            Fixture {
                ledger,
                a,
                b,
                r,
                action: GovActionId {
                    transaction_id: Hash32::from_bytes([0x30; 32]),
                    action_index: 0,
                },
                blocks: 0,
            }
        }

        /// Block 1 registers DReps `a` and `b` and submits an InfoAction; block 2 carries `a`'s
        /// `No` and `b`'s `Yes`. Both apply under `ValidateAll`. When `seq` is given, each block's
        /// delta is pushed to it.
        fn apply_setup(&mut self, mut seq: Option<&mut LedgerSeq>) {
            let f = self;
            let t1 = build(TxSpec {
                tag: 0x30,
                certs: vec![reg(&f.a), reg(&f.b)],
                proposals: vec![ProposalProcedure {
                    deposit: Lovelace(GOV_DEPOSIT),
                    return_addr: f.r.reward_addr(),
                    gov_action: GovAction::InfoAction,
                    anchor: Anchor {
                        url: String::new(),
                        data_hash: Hash32::ZERO,
                    },
                }],
                votes: vec![],
                net_deposit: 2 * DREP_DEPOSIT as i64,
                signers: vec![&f.a, &f.b],
            });
            f.apply_valid(vec![t1], seq.as_deref_mut());
            let action = f.action.clone();
            let t2 = build(TxSpec {
                tag: 0x31,
                certs: vec![],
                proposals: vec![],
                votes: vec![(&f.a, action.clone(), Vote::No), (&f.b, action, Vote::Yes)],
                net_deposit: 0,
                signers: vec![&f.a, &f.b],
            });
            f.apply_valid(vec![t2], seq);
            assert_eq!(
                f.votes(),
                vec![
                    (Voter::DRep(f.a.cred()), Vote::No),
                    (Voter::DRep(f.b.cred()), Vote::Yes)
                ]
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
                "setup: both DReps' votes are recorded"
            );
        }

        fn next_block(&mut self, txs: Vec<Transaction>) -> Block {
            self.blocks += 1;
            let mut block = block_of(txs, 10);
            block.header.block_number = BlockNo(self.blocks);
            block.header.slot = SlotNo(self.blocks);
            block.header.header_hash = Hash32::from_bytes([0xB0 + self.blocks as u8; 32]);
            if let Some(tip) = self.ledger.tip.point.hash() {
                block.header.prev_hash = *tip;
            }
            block
        }

        /// The mempool validator's verdict on `tx` against the current ledger.
        fn mempool_errors(&self, tx: &Transaction) -> Vec<ValidationError> {
            let mut utxo = UtxoSet::new();
            for input in &tx.body.inputs {
                if let Some(o) = self.ledger.utxo.utxo_set.lookup(input) {
                    utxo.insert(input.clone(), o);
                }
            }
            validate_transaction_with_context(
                tx,
                &utxo,
                &self.ledger.epochs.protocol_params,
                self.blocks + 1,
                300,
                None,
                self.ledger.mempool_validation_context(),
            )
            .err()
            .unwrap_or_default()
        }

        /// Every transaction passes the mempool validator against the pre-block ledger (they
        /// spend distinct seed inputs and do not depend on each other's validity), and the
        /// block applies under `ValidateAll`, which rejects the whole block on any Phase-1
        /// failure.
        fn apply_valid(&mut self, txs: Vec<Transaction>, seq: Option<&mut LedgerSeq>) {
            for tx in &txs {
                let errors = self.mempool_errors(tx);
                assert!(
                    errors.is_empty(),
                    "Haskell accepts tx {}; the validator raised {errors:?}",
                    tx.hash.to_hex()
                );
            }
            let block = self.next_block(txs);
            let delta = self
                .ledger
                .apply_block_with_delta(&block, BlockValidationMode::ValidateAll)
                .expect("ValidateAll applies the block");
            if let Some(seq) = seq {
                seq.push(delta);
            }
        }

        fn apply_only(&mut self, txs: Vec<Transaction>) {
            let block = self.next_block(txs);
            self.ledger
                .apply_block(&block, BlockValidationMode::ApplyOnly)
                .expect("ApplyOnly applies the block");
        }

        fn votes(&self) -> BTreeMap<Voter, Vote> {
            self.ledger
                .gov
                .governance
                .votes_by_action
                .get(&self.action)
                .map(|m| m.iter().map(|(v, p)| (v.clone(), p.vote.clone())).collect())
                .unwrap_or_default()
        }

        fn registered(&self, s: &Signer) -> bool {
            self.ledger
                .gov
                .governance
                .dreps
                .contains_key(&s.cred().to_typed_hash32())
        }

        fn only_b(&self) -> BTreeMap<Voter, Vote> {
            [(Voter::DRep(self.b.cred()), Vote::Yes)]
                .into_iter()
                .collect()
        }
    }

    /// (a) The on-chain-reachable same-tx shape: `[UnRegDRep a, RegDRep a]` + a vote by `a`.
    /// Valid under full validation (GOV sees `a` registered after CERTS), and the clearing still
    /// drops both `a`'s earlier `No` and the `Yes` this tx casts; `a` stays registered. A later
    /// vote by `a` is recorded normally.
    #[test]
    fn unreg_then_reg_with_a_vote_drops_the_vote_and_keeps_the_drep() {
        let mut f = Fixture::new();
        let action = f.action.clone();
        let t3 = build(TxSpec {
            tag: 0x32,
            certs: vec![unreg(&f.a), reg(&f.a)],
            proposals: vec![],
            votes: vec![(&f.a, action.clone(), Vote::Yes)],
            net_deposit: 0,
            signers: vec![&f.a],
        });
        f.apply_valid(vec![t3], None);
        assert!(f.registered(&f.a), "a is registered again after the tx");
        assert_eq!(
            f.votes(),
            f.only_b(),
            "both of a's votes are gone, b's stays"
        );
        // A vote by the re-registered `a` in a LATER tx is an ordinary vote.
        let t4 = build(TxSpec {
            tag: 0x33,
            certs: vec![],
            proposals: vec![],
            votes: vec![(&f.a, action, Vote::Abstain)],
            net_deposit: 0,
            signers: vec![&f.a],
        });
        f.apply_valid(vec![t4], None);
        let mut expected = f.only_b();
        expected.insert(Voter::DRep(f.a.cred()), Vote::Abstain);
        assert_eq!(f.votes(), expected);
    }

    /// The shape the `ApplyOnly` test above uses, `[UnRegDRep a]` + a vote by `a`, is NOT valid:
    /// `VotersDoNotExist` (Gov.hs L595, L604), on the mempool path and on `apply_block`.
    #[test]
    fn unreg_alone_plus_a_vote_is_voters_do_not_exist() {
        let mut f = Fixture::new();
        let action = f.action.clone();
        let t3 = build(TxSpec {
            tag: 0x32,
            certs: vec![unreg(&f.a)],
            proposals: vec![],
            votes: vec![(&f.a, action, Vote::Yes)],
            net_deposit: -(DREP_DEPOSIT as i64),
            signers: vec![&f.a],
        });
        let errors = f.mempool_errors(&t3);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::VotersDoNotExist { .. })),
            "expected VotersDoNotExist, got {errors:?}"
        );
        let block = f.next_block(vec![t3]);
        let result = f
            .ledger
            .apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            result.is_err(),
            "ValidateAll must reject the block; got {result:?}"
        );
    }

    fn vote_then_unreg(f: &Fixture) -> Vec<Transaction> {
        let t3 = build(TxSpec {
            tag: 0x32,
            certs: vec![],
            proposals: vec![],
            votes: vec![(&f.a, f.action.clone(), Vote::Yes)],
            net_deposit: 0,
            signers: vec![&f.a],
        });
        let t4 = build(TxSpec {
            tag: 0x33,
            certs: vec![unreg(&f.a)],
            proposals: vec![],
            votes: vec![],
            net_deposit: -(DREP_DEPOSIT as i64),
            signers: vec![&f.a],
        });
        vec![t3, t4]
    }

    /// (b) tx1 votes as `a` (replacing its `No` with `Yes`), tx2 in the SAME block unregisters
    /// `a`: after the block `a` has no vote on the proposal. `ApplyOnly` (replay).
    #[test]
    fn a_vote_then_an_unregistration_in_the_same_block_leaves_no_vote_apply_only() {
        let mut f = Fixture::new();
        let txs = vote_then_unreg(&f);
        f.apply_only(txs);
        assert!(!f.registered(&f.a));
        assert_eq!(f.votes(), f.only_b());
    }

    /// (c) The same block under `ValidateAll` through `apply_block_with_delta` and the
    /// `LedgerSeq`, as the node applies a peer's block, then a rollback of that block, which must
    /// restore `a`'s registration and its earlier `No`.
    #[test]
    fn a_vote_then_an_unregistration_in_the_same_block_validated_then_rolled_back() {
        let mut f = Fixture::new_unapplied();
        let mut seq = LedgerSeq::with_defaults(f.ledger.clone_without_utxos(), 100);
        f.apply_setup(Some(&mut seq));
        let before = f.ledger.tip.point.clone();
        let txs = vote_then_unreg(&f);
        f.apply_valid(txs, Some(&mut seq));
        assert!(!f.registered(&f.a), "a unregistered by the block");
        assert_eq!(f.votes(), f.only_b(), "a's vote is gone after the block");

        let n = f
            .ledger
            .rollback_via_seq(&mut seq, &before)
            .expect("the rollback target is in the window");
        assert_eq!(n, 1, "exactly the one block is rolled back");
        assert_eq!(f.ledger.tip.point, before);
        assert!(f.registered(&f.a), "the rollback restores a's registration");
        let mut expected = f.only_b();
        expected.insert(Voter::DRep(f.a.cred()), Vote::No);
        assert_eq!(f.votes(), expected, "the rollback restores a's earlier No");
    }
}
