//! A DRep that unregisters loses its votes on every proposal, in the same transaction.
//!
//! cardano-ledger rev 95b369053fd3, `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Gov.hs`
//! L609-626, the end of `govTransition`:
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
            prev_nonce: None,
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
