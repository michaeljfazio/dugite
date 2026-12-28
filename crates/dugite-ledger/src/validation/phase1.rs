//! Core Phase-1 validation rules.
//!
//! This module implements the structural rules that do not require Plutus script
//! execution. Each numbered rule corresponds to a distinct ledger invariant:
//!
//! - Rule 1  — at least one input
//! - Rule 1b — no duplicate inputs (Conway+ PV≥9 only; Haskell silently dedups at PV<9)
//! - Rule 1c — auxiliary data hash / auxiliary data consistency
//! - Rule 1d — era gating (Conway-only certs/governance in pre-Conway eras)
//! - Rule 2  — all inputs exist in the UTxO set
//! - Rule 3  — ADA value conservation
//! - Rule 3b — multi-asset conservation
//! - Rule 3c — every minting policy has a matching script
//! - Rule 4  — fee >= minimum (base + ref-script + ex-unit costs)
//! - Rule 5  — all outputs >= minimum UTxO value
//! - Rule 5a — output value CBOR size <= max_val_size
//! - Rule 5c — output addresses on the ledger's network (`WrongNetwork`)
//! - Rule 5d — withdrawal accounts on the ledger's network (`WrongNetworkWithdrawal`)
//! - Rule 5e — the body's network id is the ledger's (`WrongNetworkInTxBody`)
//! - Rule 6  — transaction size <= max_tx_size
//! - Rule 7  — TTL (time-to-live)
//! - Rule 8  — validity interval start
//! - Rule 9  — reference inputs exist and don't overlap regular inputs
//! - Rule 9b — witness completeness for inputs and withdrawals
//! - Rule 10 — required signers have matching vkey witnesses
//! - Rule 11 — collateral (Plutus transactions only; see `collateral` module)
//! - Rule 12 — script data hash (Plutus transactions only; see `scripts` module)
//! - Rule 13 — native script evaluation
//! - Rule 14 — Ed25519 vkey/bootstrap witness signature verification

use std::collections::{BTreeMap, HashSet};

use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    Certificate, NativeScript, OutputDatum, ScriptRef, Transaction,
};

use crate::utxo::UtxoLookup;

use super::scripts::{
    collect_available_script_hashes, compute_min_fee, estimate_value_cbor_size,
    evaluate_native_script_with_guards,
};
use super::size_check::expect_size;
use super::ValidationError;

// ---------------------------------------------------------------------------
// Helper: extract stake credential from a raw reward account byte string
// ---------------------------------------------------------------------------

/// Extract the stake credential from a reward account byte string.
///
/// Reward addresses have the format `header_byte || 28-byte credential hash`.
/// - Header nibble `0b1110` (`0xE0`/`0xE1`) → `VerificationKey`
/// - Header nibble `0b1111` (`0xF0`/`0xF1`) → `Script`
pub(super) fn extract_reward_credential(reward_account: &[u8]) -> Option<Credential> {
    if reward_account.len() < 29 {
        return None;
    }
    let header = reward_account[0];
    let addr_type = (header >> 4) & 0x0F;
    match addr_type {
        0b1110 => {
            let mut hash_bytes = [0u8; 28];
            hash_bytes.copy_from_slice(&reward_account[1..29]);
            Some(Credential::VerificationKey(Hash28::from_bytes(hash_bytes)))
        }
        0b1111 => {
            let mut hash_bytes = [0u8; 28];
            hash_bytes.copy_from_slice(&reward_account[1..29]);
            Some(Credential::Script(Hash28::from_bytes(hash_bytes)))
        }
        _ => None,
    }
}

/// The Dijkstra parser of a reward-account (`AccountAddress`) byte string:
/// exactly 29 bytes, header `0xE0`/`0xE1` (key hash) or `0xF0`/`0xF1` (script
/// hash). The header's low nibble is the network, and Haskell decodes only 0
/// and 1. Anything else is not an account address, so a Dijkstra predicate that
/// reads an account refuses it rather than skipping it (#1507). Returns the
/// `Hash32` key `reward_accounts` uses.
///
/// [`extract_reward_credential`] stays the pre-Dijkstra parser (it accepts a
/// longer string and any network nibble), so earlier eras are unchanged.
pub(crate) fn dijkstra_account_key(reward_account: &[u8]) -> Option<Hash32> {
    if reward_account.len() != 29 || reward_account[0] & 0x0F > 1 {
        return None;
    }
    match reward_account[0] >> 4 {
        0b1110 | 0b1111 => extract_reward_credential(reward_account).map(|c| c.to_typed_hash32()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Helper: required VKey witnesses for a certificate (conwayWitsVKeyNeeded)
// ---------------------------------------------------------------------------

/// Return the set of VKey hashes that must have corresponding witnesses for a
/// given certificate.  Script credentials return an empty set — their validation
/// is handled separately via native-script evaluation (Phase-1, Rule 13) or
/// Plutus redeemer matching (Phase-2).
///
/// Matches the Haskell `conwayWitsVKeyNeeded` / `shelleyWitsVKeyNeeded`
/// specification:
///
/// | Certificate                     | Required Witness                        |
/// |---------------------------------|-----------------------------------------|
/// | `PoolRegistration`              | Pool operator (cold) key hash AND all   |
/// |                                 | pool owner VKey hashes                  |
/// | `PoolRetirement`                | Pool operator (cold) key hash           |
/// | `StakeDelegation`               | Delegator credential key hash           |
/// | `StakeDeregistration`           | Credential key hash                     |
/// | `ConwayStakeRegistration`       | Registrant credential key hash          |
/// | `ConwayStakeDeregistration`     | Credential key hash                     |
/// | `VoteDelegation`                | Delegator credential key hash           |
/// | `StakeVoteDelegation`           | Delegator credential key hash           |
/// | `RegStakeDeleg`                 | Registrant credential key hash          |
/// | `RegStakeVoteDeleg`             | Registrant credential key hash          |
/// | `VoteRegDeleg`                  | Registrant credential key hash          |
/// | `RegDRep`                       | DRep credential key hash                |
/// | `UnregDRep`                     | DRep credential key hash                |
/// | `UpdateDRep`                    | DRep credential key hash                |
/// | `CommitteeHotAuth`              | Cold credential key hash                |
/// | `CommitteeColdResign`           | Cold credential key hash                |
/// | `StakeRegistration` (Shelley)   | None (free registration)                |
/// | `GenesisKeyDelegation`          | Genesis key hash (`gk`)                 |
/// | `MoveInstantaneousRewards`      | None here — see whole-tx genesis-quorum |
/// |                                 | check `check_mir_genesis_quorum` (#804) |
/// Lowercase hex, without pulling in the `hex` crate (dugite-ledger does not
/// depend on it).
fn to_hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn cert_required_witnesses(cert: &Certificate) -> Vec<Hash28> {
    // Helper: extract the key hash from a credential, returning None for scripts.
    let key_hash = |c: &Credential| -> Option<Hash28> {
        match c {
            Credential::VerificationKey(h) => Some(*h),
            Credential::Script(_) => None,
        }
    };

    match cert {
        // Pool registration: the pool OPERATOR (cold) key AND every owner key
        // hash must sign. Both requirements apply to a first registration and a
        // re-registration alike, in every era Shelley..Conway, with no
        // protocol-version gate (IntersectMBO/cardano-ledger @
        // f649f9751074d2ab3de033fc3912f29c9862c1f5):
        //
        // * operator: `getVKeyWitnessTxCert` -> `poolCertKeyHashWitness`
        //   (`libs/cardano-ledger-core/src/Cardano/Ledger/Core/TxCert.hs`
        //   L151-L154, `RegPool sppId -> asWitness sppId`), reached from
        //   `eras/shelley/impl/src/Cardano/Ledger/Shelley/TxCert.hs` L596
        //   and `eras/conway/impl/src/Cardano/Ledger/Conway/TxCert.hs` L795.
        // * owners: `getShelleyWitsVKeyNeededNoGov`
        //   (`eras/shelley/impl/src/Cardano/Ledger/Shelley/UTxO.hs`
        //   L210-L251, `owners` at L237-L244: `accum (RegPoolTxCert pool)`
        //   unions `sppOwners pool`), inherited by Allegra, Mary, Alonzo,
        //   Babbage and Conway (`getConwayWitsVKeyNeeded`).
        //
        // The needed set is checked by `validateNeededWitnesses`
        // (`Shelley/Rules/Utxow.hs` L412-L423, `MissingVKeyWitnessesUTXOW`).
        // dugite previously required only the owners, so anyone holding an
        // owner key could change a pool's parameters without the operator key.
        // The operator is listed once even when it is also an owner (Haskell's
        // needed set is a `Set`).
        Certificate::PoolRegistration(params) => {
            let mut needed = vec![params.operator];
            for owner in &params.pool_owners {
                if !needed.contains(owner) {
                    needed.push(*owner);
                }
            }
            needed
        }

        // Pool retirement: the operator (cold key / pool_id) must sign.
        Certificate::PoolRetirement { pool_hash, .. } => vec![*pool_hash],

        // DRep certificates: credential key hash.
        Certificate::RegDRep { credential, .. }
        | Certificate::UnregDRep { credential, .. }
        | Certificate::UpdateDRep { credential, .. } => key_hash(credential).into_iter().collect(),

        // Committee certificates: cold credential key hash.
        Certificate::CommitteeHotAuth {
            cold_credential, ..
        }
        | Certificate::CommitteeColdResign {
            cold_credential, ..
        } => key_hash(cold_credential).into_iter().collect(),

        // Delegation and deregistration certificates with credential field.
        Certificate::StakeDelegation { credential, .. }
        | Certificate::VoteDelegation { credential, .. }
        | Certificate::StakeVoteDelegation { credential, .. }
        | Certificate::RegStakeDeleg { credential, .. }
        | Certificate::RegStakeVoteDeleg { credential, .. }
        | Certificate::VoteRegDeleg { credential, .. }
        | Certificate::StakeDeregistration(credential)
        | Certificate::ConwayStakeRegistration { credential, .. }
        | Certificate::ConwayStakeDeregistration { credential, .. } => {
            key_hash(credential).into_iter().collect()
        }

        // Shelley stake registration (cert tag 0) — no witness required.
        Certificate::StakeRegistration(_) => vec![],

        // GenesisDelegCert `gk _ _`: the named genesis (cold) key must sign.
        // Reference: Haskell `shelleyWitsVKeyNeeded` /
        // `Cardano.Ledger.Shelley.Rules.Utxow` — every `GenesisDelegCert`
        // contributes its genesis key hash to `neededWitnessKeys`. #804:
        // this was previously `vec![]`, silently accepting an unwitnessed
        // genesis-key delegation on the live ValidateAll path.
        //
        // `genesis_hash` is Hash32 (zero-padded from the on-wire 28-byte
        // hash); truncate to the first 28 bytes to match the Hash28 witness
        // key-hash domain (mirrors `eras::common::enqueue_genesis_key_delegations`).
        Certificate::GenesisKeyDelegation { genesis_hash, .. } => {
            let mut buf = [0u8; 28];
            buf.copy_from_slice(&genesis_hash.as_bytes()[..28]);
            vec![Hash28::from_bytes(buf)]
        }

        // MIR certs require NO per-cert VKey witness here — Haskell's
        // genesis-delegate quorum check (`validateMIRInsufficientGenesisSigs`
        // / `MIRInsufficientGenesisSigsUTXOW`) is a WHOLE-TRANSACTION
        // predicate over ALL of `dsGenDelegs`'s delegate keys, not a
        // per-certificate requirement — see `check_mir_genesis_quorum` in
        // `validation::mir` (#804).
        Certificate::MoveInstantaneousRewards { .. } => vec![],
    }
}

/// The SCRIPT hash a certificate requires a witness for, if its subject
/// credential is script-based.
///
/// Mirrors Haskell `getScriptWitnessConwayTxCert`
/// (`Cardano.Ledger.Conway.TxCert`) exactly:
///
/// ```haskell
/// ConwayRegCert _ SNothing     -> Nothing            -- reg_cert (idx 0)
/// ConwayRegCert cred (SJust _) -> credScriptHash cred -- reg_deposit_cert (idx 7)
/// ConwayUnRegCert cred _       -> credScriptHash cred -- idx 1 / 8
/// ConwayDelegCert cred _       -> credScriptHash cred -- idx 2 / 9 / 10
/// ConwayRegDelegCert cred _ _  -> credScriptHash cred -- idx 11 / 12 / 13
/// ConwayTxCertPool {}          -> Nothing            -- "PoolIds can't be Scripts"
/// ConwayAuthCommitteeHotKey / ResignCommitteeColdKey -> cold cred
/// ConwayRegDRep / UnRegDRep / UpdateDRep             -> cred
/// ```
///
/// The ONLY permissionless case is the deposit-less Shelley-compatible
/// `reg_cert` (index 0). Haskell's own comment explains why it is special:
/// "we preserve the old behavior of not requiring a witness for staking
/// credential registration, but only during the transitional period of Conway
/// era and only for staking credential registration certificates without a
/// deposit."
///
/// This is easy to get wrong in two directions, and dugite got it wrong in the
/// widest one: `cert_required_witnesses` above returns `None` for every script
/// credential (it only ever produced vkey requirements), and there was no
/// complementary script check at all. The result was that dugite accepted ANY
/// certificate whose subject is a script credential with no script witness
/// whatsoever — registration, deregistration, delegation, DRep and committee
/// certificates alike. cardano-node 11.0.1 rejects those with
/// `ConwayUtxowFailure (MissingScriptWitnessesUTXOW ...)`, so this was an
/// accept-set divergence in the dangerous direction: dugite too lax.
fn cert_required_script_witness(cert: &Certificate) -> Option<Hash28> {
    let script_hash = |c: &Credential| -> Option<Hash28> {
        match c {
            Credential::Script(h) => Some(*h),
            Credential::VerificationKey(_) => None,
        }
    };

    match cert {
        // Shelley `reg_cert` (index 0), no deposit field: permissionless by
        // design during the Conway transitional period. NOT a gap.
        Certificate::StakeRegistration(_) => None,

        // Conway `reg_deposit_cert` (index 7) carries an explicit deposit and
        // DOES require the credential to authorise it.
        Certificate::ConwayStakeRegistration { credential, .. } => script_hash(credential),

        // Deregistration (index 1 and 8) reclaims the deposit — always witnessed.
        Certificate::StakeDeregistration(credential)
        | Certificate::ConwayStakeDeregistration { credential, .. } => script_hash(credential),

        // Delegation (2 / 9 / 10) and the combined register+delegate forms
        // (11 / 12 / 13) are always witnessed — note the combined forms are
        // witnessed even though they also perform a registration.
        Certificate::StakeDelegation { credential, .. }
        | Certificate::VoteDelegation { credential, .. }
        | Certificate::StakeVoteDelegation { credential, .. }
        | Certificate::RegStakeDeleg { credential, .. }
        | Certificate::RegStakeVoteDeleg { credential, .. }
        | Certificate::VoteRegDeleg { credential, .. } => script_hash(credential),

        // Committee certificates (14 / 15) are witnessed by the COLD credential.
        Certificate::CommitteeHotAuth {
            cold_credential, ..
        }
        | Certificate::CommitteeColdResign {
            cold_credential, ..
        } => script_hash(cold_credential),

        // DRep certificates (16 / 17 / 18).
        Certificate::RegDRep { credential, .. }
        | Certificate::UnregDRep { credential, .. }
        | Certificate::UpdateDRep { credential, .. } => script_hash(credential),

        // Pool certificates can never carry a script credential — Haskell's
        // `getScriptWitnessConwayTxCert` returns Nothing unconditionally for
        // them ("PoolIds can't be Scripts").
        Certificate::PoolRegistration(_) | Certificate::PoolRetirement { .. } => None,

        // Pre-Conway certificates with no script-credential form.
        Certificate::GenesisKeyDelegation { .. } | Certificate::MoveInstantaneousRewards { .. } => {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Native-script evaluation (Haskell `ScriptWitnessNotValidatingUTXOW`)
// ---------------------------------------------------------------------------

/// The hashes of every script the transaction NEEDS: Haskell
/// `getScriptsHashesNeeded (getScriptsNeeded utxo txBody)`.
///
/// Mirrors `getConwayScriptsNeeded` (`eras/conway/impl/src/Cardano/Ledger/
/// Conway/UTxO.hs:62-105`, cardano-ledger f649f975): spending, withdrawing,
/// certifying, minting, voting and proposing purposes. Dijkstra adds the
/// guarding purpose (`getDijkstraScriptsNeeded`, `eras/dijkstra/impl/src/
/// Cardano/Ledger/Dijkstra/UTxO.hs:174-184`): every script-credential guard.
/// Earlier eras are subsets of this: their transactions cannot carry votes,
/// proposals or guards, so those purposes contribute nothing there.
///
/// - Spending: the payment credential of each SPENDING input's output
///   (`getSpendingScriptsNeeded`). Reference inputs are never authorised, so
///   they need nothing; an input missing from the UTxO contributes nothing
///   (it is reported elsewhere as `BadInputsUTxO`).
/// - Certifying: `getScriptWitnessTxCert`, the same per-certificate rule as
///   [`cert_required_script_witness`].
pub(crate) fn script_hashes_needed(tx: &Transaction, utxo_set: &dyn UtxoLookup) -> HashSet<Hash28> {
    let body = &tx.body;
    let mut needed: HashSet<Hash28> = HashSet::new();
    let script_of = |c: &Credential| match c {
        Credential::Script(h) => Some(*h),
        Credential::VerificationKey(_) => None,
    };

    for input in &body.inputs {
        if let Some(utxo) = utxo_set.lookup(input) {
            if let Some(h) = utxo.address.payment_credential().and_then(script_of) {
                needed.insert(h);
            }
        }
    }
    for reward_account in body.withdrawals.keys() {
        if let Some(h) = extract_reward_credential(reward_account)
            .as_ref()
            .and_then(script_of)
        {
            needed.insert(h);
        }
    }
    for cert in &body.certificates {
        if let Some(h) = cert_required_script_witness(cert) {
            needed.insert(h);
        }
    }
    needed.extend(body.mint.keys().copied());
    for voter in body.voting_procedures.keys() {
        match voter {
            dugite_primitives::transaction::Voter::ConstitutionalCommittee(c)
            | dugite_primitives::transaction::Voter::DRep(c) => {
                if let Some(h) = script_of(c) {
                    needed.insert(h);
                }
            }
            dugite_primitives::transaction::Voter::StakePool(_) => {}
        }
    }
    for proposal in &body.proposal_procedures {
        use dugite_primitives::transaction::GovAction;
        match &proposal.gov_action {
            GovAction::ParameterChange {
                policy_hash: Some(h),
                ..
            }
            | GovAction::TreasuryWithdrawals {
                policy_hash: Some(h),
                ..
            } => {
                needed.insert(*h);
            }
            _ => {}
        }
    }
    for guard in &body.guards {
        if let Some(h) = script_of(guard) {
            needed.insert(h);
        }
    }
    needed
}

/// Every NATIVE script the transaction provides, keyed by its hash: the
/// native part of Haskell's `ScriptsProvided`.
///
/// Before Babbage that is the witness set alone (`getScriptsProvided _ tx =
/// ScriptsProvided (tx ^. witsTxL . scriptTxWitsL)`, `eras/shelley/impl/src/
/// Cardano/Ledger/Shelley/UTxO.hs:171`, and `eras/alonzo/impl/src/Cardano/
/// Ledger/Alonzo/UTxO.hs:119`). From Babbage on it is `getBabbageScriptsProvided`
/// (`eras/babbage/impl/src/Cardano/Ledger/Babbage/UTxO.hs:136-146`):
///
/// ```haskell
/// ins = (txBody ^. referenceInputsTxBodyL) `Set.union` (txBody ^. inputsTxBodyL)
/// ans = getReferenceScripts utxo ins `Map.union` (tx ^. witsTxL . scriptTxWitsL)
/// ```
///
/// so the reference scripts on spending AND reference inputs are provided
/// exactly like witness scripts. A Dijkstra top-level transaction also takes
/// the native reference scripts on its sub-transactions' inputs. See
/// [`sub_tx_native_scripts_provided`] for what is deliberately left out
/// (#1286, #1289).
///
/// Hashes are taken over each script's ORIGINAL bytes where they were
/// decoded: the witness set's raw CBOR, and for a reference script the memo
/// bytes it carries (`ScriptRef::NativeScript::raw_cbor`, persisted with the
/// UTxO, #1275).
pub(crate) fn native_scripts_provided(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> BTreeMap<Hash28, NativeScript> {
    let mut provided: BTreeMap<Hash28, NativeScript> = BTreeMap::new();
    let babbage_onwards = tx.era >= Era::Babbage;

    // Reference scripts of the given inputs. Haskell's left-biased union puts
    // them first; a hash names one script, so the order cannot change a result.
    let add_refs =
        |provided: &mut BTreeMap<Hash28, NativeScript>,
         inputs: &[dugite_primitives::transaction::TransactionInput],
         reference_inputs: &[dugite_primitives::transaction::TransactionInput]| {
            for input in reference_inputs.iter().chain(inputs.iter()) {
                if let Some(utxo) = utxo_set.lookup(input) {
                    if let Some(
                        script_ref @ ScriptRef::NativeScript {
                            script: ns,
                            raw_cbor: _,
                        },
                    ) = &utxo.script_ref
                    {
                        // Hash over the script's own original bytes (#1275), the
                        // same function Rule 9b and the fee/size path use.
                        let hash = super::scripts::compute_script_ref_hash(script_ref);
                        provided.entry(hash).or_insert_with(|| ns.clone());
                    }
                }
            }
        };

    if babbage_onwards {
        add_refs(&mut provided, &tx.body.inputs, &tx.body.reference_inputs);
    }
    for (hash, ns) in super::scripts::witness_native_hashes(tx) {
        provided.entry(hash).or_insert_with(|| ns.clone());
    }
    for (hash, ns) in sub_tx_native_scripts_provided(tx, utxo_set) {
        provided.entry(hash).or_insert(ns);
    }
    provided
}

/// The native scripts a Dijkstra transaction's sub-transactions provide to the
/// top level: the native reference scripts on each sub-transaction's spending
/// and reference inputs, and the native scripts in each sub-transaction's
/// witness set. A reference script is hashed over the original bytes it
/// carries (#1275); a witness script over the original span of the
/// sub-transaction's raw witness-set CBOR (#1289). Empty before Dijkstra, even
/// when a hand-built transaction carries sub-transactions.
///
/// Haskell's `getDijkstraScriptsProvided`
/// (`eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/UTxO.hs:153-172`) provides
/// more than this. The rest is left out on purpose, failing closed:
///
/// - Sub-transaction PLUTUS scripts, for a TOP-level need. The top-level Plutus pipeline
///   (script versions, redeemer purposes, the has-Plutus gate) reads only
///   top-level scripts. Counting them would accept a Plutus-locked input with
///   no redeemer and no execution.
///
/// A witness script must be hashed over its ORIGINAL bytes because Haskell's
/// `hashScript` is `hashWith (\x -> scriptPrefixTag x <> originalBytes x)`
/// (`libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs:615-619`,
/// cardano-ledger 95b369053fd3) and `DijkstraNativeScript` is a `MemoBytes`
/// (`Dijkstra/Scripts.hs:327`). Both decoders accept a non-canonical (e.g.
/// indefinite-length) native script, and its re-encode differs from the
/// original. A spender who supplies a non-canonical S' for an input locked by
/// hash(canonical S) gets `hash(S')` in Haskell, which does not satisfy the
/// lock; a re-encode would find hash(S) and accept.
pub(crate) fn sub_tx_native_scripts_provided(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> BTreeMap<Hash28, NativeScript> {
    let mut provided: BTreeMap<Hash28, NativeScript> = BTreeMap::new();
    if tx.era < Era::Dijkstra {
        return provided;
    }
    for sub in &tx.body.sub_transactions {
        for input in sub.reference_inputs.iter().chain(sub.inputs.iter()) {
            if let Some(utxo) = utxo_set.lookup(input) {
                if let Some(
                    script_ref @ ScriptRef::NativeScript {
                        script: ns,
                        raw_cbor: _,
                    },
                ) = &utxo.script_ref
                {
                    let hash = super::scripts::compute_script_ref_hash(script_ref);
                    provided.entry(hash).or_insert_with(|| ns.clone());
                }
            }
        }
        for (hash, ns) in super::scripts::sub_tx_witness_native_hashes(sub) {
            provided.entry(hash).or_insert_with(|| ns.clone());
        }
    }
    provided
}

/// The hashes, in ascending order, of the native scripts that fail: the set
/// Haskell reports in `ScriptWitnessNotValidatingUTXOW`.
///
/// From Babbage on, `validateFailedBabbageScripts` (`eras/babbage/impl/src/
/// Cardano/Ledger/Babbage/Rules/Utxow.hs:211-229`, cardano-ledger f649f975)
/// evaluates every PROVIDED native script whose hash is NEEDED:
///
/// ```haskell
/// Map.filterWithKey
///   ( \scriptHash script -> case getNativeScript script of
///       Nothing -> False
///       Just nativeScript ->
///         scriptHash `Set.member` neededHashes
///           && not (validateNativeScript tx nativeScript) )
///   scriptsProvided
/// ```
///
/// `babbageUtxowTransition` runs it first among the UTXOW checks
/// (`Utxow.hs:349`), and Conway uses that same transition
/// (`eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Utxow.hs:198`). Dijkstra
/// runs it per level with each level's own needed set (`Rules/Utxow.hs:249`,
/// `Rules/SubUtxow.hs:234`).
///
/// Before Babbage, `validateFailedNativeScripts` (`eras/shelley/impl/src/
/// Cardano/Ledger/Shelley/Rules/Utxow.hs:366-373`, also called from Alonzo at
/// `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs:326`) has NO
/// needed filter: every witness native script is evaluated. An unneeded one is
/// also `ExtraneousScriptWitnessesUTXOW` there, so the filter changes only
/// which errors are reported, never the verdict.
///
/// `validateNativeScript` evaluates against the key hashes of the vkey
/// witnesses only, never the bootstrap witnesses (`vhks = Set.map witVKeyHash
/// (tx ^. witsTxL . addrTxWitsL)`), and against the transaction's own validity
/// interval (`validateTimelock`, `eras/allegra/impl/src/Cardano/Ledger/Allegra/
/// Tx.hs:104-109`). Dijkstra adds the declared guards for `RequireGuard`
/// (`validateDijkstraNativeScript`, `eras/dijkstra/impl/src/Cardano/Ledger/
/// Dijkstra/Tx.hs:327-337`); before Dijkstra `body.guards` is empty.
pub(crate) fn failed_native_script_hashes(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> Vec<Hash28> {
    let provided = native_scripts_provided(tx, utxo_set);
    if provided.is_empty() {
        return Vec::new();
    }
    let needed = if tx.era >= Era::Babbage {
        Some(script_hashes_needed(tx, utxo_set))
    } else {
        None
    };
    failing_native_scripts_among(tx, &provided, needed.as_ref())
}

/// The script hashes one Dijkstra sub-transaction NEEDS: Haskell's
/// `getDijkstraScriptsNeeded utxo (subTx ^. bodyTxL)` (`eras/dijkstra/impl/src/
/// Cardano/Ledger/Dijkstra/UTxO.hs:171-181`, cardano-ledger a88b60bd), the same
/// purposes [`script_hashes_needed`] computes for a top-level body, over the
/// sub-transaction's OWN fields. `mkDijkstraStAnnSubTx` computes it against the
/// ledger's UTxO before the transaction (`Dijkstra.hs:177`), so an input
/// produced by a sibling sub-transaction resolves to nothing and needs nothing.
pub(crate) fn sub_tx_script_hashes_needed(
    sub: &dugite_primitives::transaction::SubTransaction,
    utxo_set: &dyn UtxoLookup,
) -> HashSet<Hash28> {
    let envelope = Transaction {
        hash: sub.tx_id,
        era: Era::Dijkstra,
        body: dugite_primitives::transaction::TransactionBody {
            inputs: sub.inputs.clone(),
            withdrawals: sub.withdrawals.clone(),
            certificates: sub.certificates.clone(),
            mint: sub.mint.clone(),
            voting_procedures: sub.voting_procedures.clone(),
            proposal_procedures: sub.proposal_procedures.clone(),
            guards: sub.guards.clone(),
            ..Default::default()
        },
        witness_set: Default::default(),
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    script_hashes_needed(&envelope, utxo_set)
}

/// Every script hash needed by any of a Dijkstra transaction's
/// sub-transactions: the `scriptsNeededStAnnTx <$> subStAnnTxs` half of
/// `allScriptHashesNeeded` (`Dijkstra/Rules/Utxow.hs:242-246`). Empty before
/// Dijkstra.
pub(crate) fn sub_txs_script_hashes_needed(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> HashSet<Hash28> {
    let mut needed = HashSet::new();
    if tx.era < Era::Dijkstra {
        return needed;
    }
    for sub in &tx.body.sub_transactions {
        needed.extend(sub_tx_script_hashes_needed(sub, utxo_set));
    }
    needed
}

/// The hashes of the scripts in the sub-transactions' WITNESS sets: the
/// `foldMap (Map.keysSet . (^. witsTxL . scriptTxWitsL)) subTxs` half of
/// `witnessScripts` (`Dijkstra/Rules/Utxow.hs:253-255`). Empty before Dijkstra.
///
/// A native script is hashed over its ORIGINAL bytes, recovered from the raw
/// witness-set CBOR the decoder kept on the sub-transaction (#1289), as Haskell
/// hashes `originalBytes`; an in-memory sub-transaction falls back to a
/// re-encode.
pub(crate) fn sub_txs_witness_script_hashes(tx: &Transaction) -> HashSet<Hash28> {
    let mut hashes = HashSet::new();
    if tx.era < Era::Dijkstra {
        return hashes;
    }
    for sub in &tx.body.sub_transactions {
        let ws = &sub.witness_set;
        for (hash, _) in super::scripts::sub_tx_witness_native_hashes(sub) {
            hashes.insert(hash);
        }
        for s in &ws.plutus_v1_scripts {
            hashes.insert(dugite_primitives::hash::blake2b_224_tagged(1, s));
        }
        for s in &ws.plutus_v2_scripts {
            hashes.insert(dugite_primitives::hash::blake2b_224_tagged(2, s));
        }
        for s in &ws.plutus_v3_scripts {
            hashes.insert(dugite_primitives::hash::blake2b_224_tagged(3, s));
        }
    }
    hashes
}

/// The hashes of the reference scripts (every language) on the
/// sub-transactions' spending and reference inputs, looked up in the original
/// UTxO: the sub-transaction half of `allRefScriptInputs`
/// (`Dijkstra/Rules/Utxow.hs:256-265`). Empty before Dijkstra.
pub(crate) fn sub_txs_reference_script_hashes(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> HashSet<Hash28> {
    let mut hashes = HashSet::new();
    if tx.era < Era::Dijkstra {
        return hashes;
    }
    for sub in &tx.body.sub_transactions {
        for input in sub.reference_inputs.iter().chain(sub.inputs.iter()) {
            if let Some(utxo) = utxo_set.lookup(input) {
                if let Some(script_ref) = &utxo.script_ref {
                    hashes.insert(super::scripts::compute_script_ref_hash(script_ref));
                }
            }
        }
    }
    hashes
}

/// The native scripts a Dijkstra SUB-transaction's own UTXOW evaluates from.
///
/// `mkDijkstraStAnnSubTx` is handed the TOP-level `scriptsProvided`
/// (`eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra.hs:123, 130, 174, 194`,
/// cardano-ledger a88b60bd), which `getDijkstraScriptsProvided`
/// (`Dijkstra/UTxO.hs:150-169`) aggregates over the parent and EVERY
/// sub-transaction. `dijkstraSubUtxowTransition` runs
/// `validateFailedBabbageScripts tx scriptsProvided scriptHashesNeeded` with it
/// (`Dijkstra/Rules/SubUtxow.hs:230-234`). So a native script the PARENT (or a
/// sibling) supplies for a sub-transaction's need is evaluated at the sub
/// level, against the sub-transaction's own signers, interval and guards.
///
/// This is [`native_scripts_provided`]: the parent's witness set over its
/// original bytes, its reference scripts, and every sub-transaction's native
/// reference and witness scripts, the latter over their original bytes too
/// (#1289).
pub(crate) fn dijkstra_sub_level_native_scripts_provided(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> BTreeMap<Hash28, NativeScript> {
    native_scripts_provided(tx, utxo_set)
}

/// The hashes of every PLUTUS script a Dijkstra transaction provides at any
/// level: the parent's and every sub-transaction's witness Plutus scripts, and
/// the Plutus reference scripts on the parent's and every sub-transaction's
/// spending and reference inputs (the Plutus part of
/// `getDijkstraScriptsProvided`, `Dijkstra/UTxO.hs:150-169`).
pub(crate) fn dijkstra_aggregate_plutus_script_hashes(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> HashSet<Hash28> {
    let mut hashes = HashSet::new();
    let mut add_wits = |ws: &dugite_primitives::transaction::TransactionWitnessSet| {
        for s in &ws.plutus_v1_scripts {
            hashes.insert(dugite_primitives::hash::blake2b_224_tagged(1, s));
        }
        for s in &ws.plutus_v2_scripts {
            hashes.insert(dugite_primitives::hash::blake2b_224_tagged(2, s));
        }
        for s in &ws.plutus_v3_scripts {
            hashes.insert(dugite_primitives::hash::blake2b_224_tagged(3, s));
        }
    };
    add_wits(&tx.witness_set);
    for sub in &tx.body.sub_transactions {
        add_wits(&sub.witness_set);
    }
    let inputs = tx
        .body
        .inputs
        .iter()
        .chain(tx.body.reference_inputs.iter())
        .chain(
            tx.body
                .sub_transactions
                .iter()
                .flat_map(|s| s.inputs.iter().chain(s.reference_inputs.iter())),
        );
    for input in inputs {
        if let Some(utxo) = utxo_set.lookup(input) {
            if let Some(script_ref) = &utxo.script_ref {
                if !matches!(script_ref, ScriptRef::NativeScript { .. }) {
                    hashes.insert(super::scripts::compute_script_ref_hash(script_ref));
                }
            }
        }
    }
    hashes
}

/// The hashes, in ascending order, of the native scripts in `provided` that
/// are NEEDED (`needed`, or every provided script when `None`) and fail when
/// evaluated against `tx`'s vkey witnesses, validity interval and guards. The
/// core of [`failed_native_script_hashes`], shared with the Dijkstra
/// sub-transaction rule, whose provided set is the aggregate one.
pub(crate) fn failing_native_scripts_among(
    tx: &Transaction,
    provided: &BTreeMap<Hash28, NativeScript>,
    needed: Option<&HashSet<Hash28>>,
) -> Vec<Hash28> {
    let signers: HashSet<Hash32> = tx
        .witness_set
        .vkey_witnesses
        .iter()
        .map(|w| dugite_primitives::hash::blake2b_224(&w.vkey).to_hash32_padded())
        .collect();
    let guards: HashSet<Credential> = tx.body.guards.iter().cloned().collect();
    // Issue #787: timelocks evaluate against the TX'S OWN validity interval
    // (`invalid_before` = `validity_interval_start`, `invalid_hereafter` = `ttl`).
    let invalid_before = tx.body.validity_interval_start;
    let invalid_hereafter = tx.body.ttl;

    // `provided` is a BTreeMap, so the failures come out in ascending hash
    // order: the order of Haskell's `Set ScriptHash`.
    provided
        .iter()
        .filter(|(hash, _)| needed.is_none_or(|n| n.contains(hash)))
        .filter(|(_, script)| {
            !evaluate_native_script_with_guards(
                script,
                &signers,
                invalid_before,
                invalid_hereafter,
                &guards,
            )
        })
        .map(|(hash, _)| *hash)
        .collect()
}

// ---------------------------------------------------------------------------
// Helper: check if the transaction involves any multi-asset tokens
// ---------------------------------------------------------------------------

/// A token bundle summed without overflow: `(policy, asset) -> quantity`.
type WideAssets = std::collections::BTreeMap<
    (
        dugite_primitives::hash::PolicyId,
        dugite_primitives::value::AssetName,
    ),
    u128,
>;

/// Add `from` into `into`, quantity by quantity.
fn add_assets(into: &mut WideAssets, from: &dugite_primitives::value::MultiAsset) {
    for (policy, assets) in from {
        for (name, qty) in assets {
            *into.entry((*policy, name.clone())).or_insert(0) += *qty as u128;
        }
    }
}

/// The failure payload's `WideValue`: no zero quantities, nothing clamped.
fn wide_value(coin: u128, assets: &WideAssets) -> dugite_primitives::value::WideValue {
    let mut multi_asset: std::collections::BTreeMap<_, std::collections::BTreeMap<_, u128>> =
        std::collections::BTreeMap::new();
    for ((policy, name), qty) in assets {
        if *qty != 0 {
            multi_asset
                .entry(*policy)
                .or_default()
                .insert(name.clone(), *qty);
        }
    }
    dugite_primitives::value::WideValue { coin, multi_asset }
}

/// Return `true` when any input UTxO or output carries non-ADA tokens.
pub(super) fn has_multi_assets_in_tx(tx: &Transaction, utxo_set: &dyn UtxoLookup) -> bool {
    for input in &tx.body.inputs {
        if let Some(output) = utxo_set.lookup(input) {
            if !output.value.multi_asset.is_empty() {
                return true;
            }
        }
    }
    tx.body
        .outputs
        .iter()
        .any(|o| !o.value.multi_asset.is_empty())
}

// ---------------------------------------------------------------------------
// Helper: Dijkstra batch value conservation (consumed / produced over every level)
// ---------------------------------------------------------------------------

/// Asset key of the multi-asset balance below.
type AssetKey = (
    dugite_primitives::hash::PolicyId,
    dugite_primitives::value::AssetName,
);

/// Consumed and produced value of a Dijkstra transaction, summed over the
/// top-level transaction and every sub-transaction (#1507).
pub(super) struct DijkstraBatchBalance {
    /// Lovelace consumed: inputs, withdrawals and refunds of every level.
    pub(super) consumed: u128,
    /// Lovelace produced: outputs, donation and proposal deposits of every
    /// level, the top-level fee, and the deposits of the batch's certificates.
    pub(super) produced: u128,
    /// Per asset, `inputs + mint - outputs` over every level. Every entry is
    /// zero exactly when the multi-asset parts of consumed and produced agree.
    pub(super) assets: BTreeMap<AssetKey, i128>,
}

/// Value conservation over a whole Dijkstra batch, as cardano-ledger
/// a88b60bdcf32 (the conformance pin) computes it (#1507).
///
/// `Rules/Utxo.hs:406-407` checks it once, in the top-level UTXO, against the
/// ORIGINAL UTxO; `Rules/Utxo.hs:325-341` compares
/// `dijkstraConsumed pp utxo txBody` with `produced pp pState txBody`. Both are
/// the Dijkstra `EraUTxO` methods, `UTxO.hs:88-129`:
///
/// ```haskell
/// getConsumedDijkstraValue pp lookupStakingDeposit utxo txBody =
///   withBothTxLevels txBody
///     (\topTxBody -> txBodyConsumedValue topTxBody <> subTransactionsConsumedValue topTxBody)
///     txBodyConsumedValue
///   where
///     txBodyConsumedValue = getConsumedMaryValue pp lookupStakingDeposit utxo
///     subTransactionsConsumedValue topTxBody =
///       foldMap' (getConsumedValue pp lookupStakingDeposit utxo . view bodyTxL)
///                (topTxBody ^. subTransactionsTxBodyL)
///
/// dijkstraProducedValue pp isRegPoolId topTxBody =
///   commonProduced topTxBody
///     <> foldMap' (commonProduced . (^. bodyTxL)) subTxs
///     <> inject (topTxBody ^. feeTxBodyL)
///     <> inject (getTotalDepositsTxCerts pp isRegPoolId batchTxCerts)
///   where
///     commonProduced txBody =
///       sumAllValue (txBody ^. outputsTxBodyL)
///         <> inject (txBody ^. treasuryDonationTxBodyL)
///         <> inject (conwayProposalsDeposits pp txBody)
///         <> burnedMultiAssets txBody
///     batchTxCerts = foldMap' (^. bodyTxL . certsTxBodyL) subTxs <> (topTxBody ^. certsTxBodyL)
/// ```
///
/// Per level, `getConsumedMaryValue` (`Mary/UTxO.hs:72-81`) is the level's
/// inputs resolved in the original UTxO, its refunds and withdrawals, and its
/// positive mint; `burnedMultiAssets` puts its negative mint on the produced
/// side. Only the top level has a fee. Deposits are taken over the batch's
/// certificates together, so a pool registered at two levels pays one deposit
/// (`shelleyTotalDepositsTxCerts`, `Shelley/TxCert.hs:618-630`). Refunds are
/// `dijkstraTotalRefundsTxCerts` (`Dijkstra/TxCert.hs:236-239`): the amount an
/// `UnRegDepositTxCert` or `UnRegDRepTxCert` declares. SUBUTXO has no balance
/// check of its own (`Rules/SubUtxo.hs:333`, `ValueNotConservedUTxO` is
/// "Impossible" there).
///
/// Every level's inputs are resolved in the original UTxO exactly as
/// `txInsFilter` does: an input that is not there contributes nothing, and an
/// input two levels spend counts at each. Such a batch is refused anyway
/// (`dijkstra_batch_input_checks`), but the balance never depends on that.
pub(super) fn dijkstra_batch_balance(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    params: &ProtocolParameters,
    registered_pools: Option<&dyn super::Contains<Hash28>>,
) -> DijkstraBatchBalance {
    use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
    use dugite_primitives::value::{AssetName, Lovelace};

    struct Level<'a> {
        inputs: &'a [TransactionInput],
        outputs: &'a [TransactionOutput],
        withdrawals: &'a BTreeMap<Vec<u8>, Lovelace>,
        certificates: &'a [Certificate],
        mint: &'a BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>>,
        donation: Option<Lovelace>,
        direct_deposits: &'a BTreeMap<Vec<u8>, Lovelace>,
        proposals: usize,
    }

    let body = &tx.body;
    let mut levels = vec![Level {
        inputs: &body.inputs,
        outputs: &body.outputs,
        withdrawals: &body.withdrawals,
        certificates: &body.certificates,
        mint: &body.mint,
        donation: body.donation,
        direct_deposits: &body.direct_deposits,
        proposals: body.proposal_procedures.len(),
    }];
    for sub in &body.sub_transactions {
        levels.push(Level {
            inputs: &sub.inputs,
            outputs: &sub.outputs,
            withdrawals: &sub.withdrawals,
            certificates: &sub.certificates,
            mint: &sub.mint,
            donation: sub.donation,
            direct_deposits: &sub.direct_deposits,
            proposals: sub.proposal_procedures.len(),
        });
    }

    let mut consumed: u128 = 0;
    // The fee is the top level's alone.
    let mut produced: u128 = body.fee.0 as u128;
    let mut assets: BTreeMap<AssetKey, i128> = BTreeMap::new();

    for level in &levels {
        // A level's inputs are a set (`inputsTxBodyL`): each counts once.
        let mut own: HashSet<&TransactionInput> = HashSet::new();
        for input in level.inputs {
            if !own.insert(input) {
                continue;
            }
            // `txInsFilter utxo inputs`: an input not in the UTxO adds nothing.
            let Some(output) = utxo_set.lookup(input) else {
                continue;
            };
            consumed += output.value.coin.0 as u128;
            for (policy, names) in &output.value.multi_asset {
                for (name, qty) in names {
                    *assets.entry((*policy, name.clone())).or_insert(0) += *qty as i128;
                }
            }
        }

        consumed += level
            .withdrawals
            .values()
            .map(|l| l.0 as u128)
            .sum::<u128>();
        for cert in level.certificates {
            if let Certificate::ConwayStakeDeregistration { refund, .. }
            | Certificate::UnregDRep { refund, .. } = cert
            {
                consumed += refund.0 as u128;
            }
        }
        for (policy, names) in level.mint {
            for (name, qty) in names {
                *assets.entry((*policy, name.clone())).or_insert(0) += *qty as i128;
            }
        }

        for output in level.outputs {
            produced += output.value.coin.0 as u128;
            for (policy, names) in &output.value.multi_asset {
                for (name, qty) in names {
                    *assets.entry((*policy, name.clone())).or_insert(0) -= *qty as i128;
                }
            }
        }
        produced += level.donation.map(|d| d.0 as u128).unwrap_or(0);
        // `localProducedValue` adds `fold directDeposits` (cardano-ledger 95b369053fd3,
        // `Dijkstra/UTxO.hs:140-145`), summed over every level by `dijkstraProducedValue`
        // (L115-117): a direct deposit moves lovelace from the batch into an account.
        produced += level
            .direct_deposits
            .values()
            .map(|l| l.0 as u128)
            .sum::<u128>();
        produced += level.proposals as u128 * params.gov_action_deposit.0 as u128;
    }

    // `batchTxCerts`: every sub-transaction's certificates, then the top level's.
    let batch_certs: Vec<Certificate> = body
        .sub_transactions
        .iter()
        .flat_map(|s| s.certificates.iter().cloned())
        .chain(body.certificates.iter().cloned())
        .collect();
    let (deposits, _) =
        super::conway::calculate_deposits_and_refunds(&batch_certs, params, registered_pools, None);
    produced += deposits as u128;

    DijkstraBatchBalance {
        consumed,
        produced,
        assets,
    }
}

/// The batch's input tests that Haskell runs before the top-level value check
/// (#1507): each sub-transaction's in SUBUTXO, then the top level's
/// double-spend test in UTXO. cardano-ledger a88b60bdcf32:
///
/// ```haskell
/// -- Rules/SubUtxo.hs:250-253, per sub-transaction, in order
/// runTest $ Shelley.validateBadInputsUTxO originalUtxo (inputs `Set.union` refInputs)
/// runTest $ Shelley.validateBadInputsUTxO (utxosUtxo utxoState) inputs
/// -- Rules/Utxo.hs:395-396, the top level after SUBLEDGERS
/// {- SpendInputsOf txTop ⊆ dom(utxo_s) — prevents double-spend with subtxs -}
/// runTest $ Shelley.validateBadInputsUTxO (utxosUtxo utxos) inputs
/// ```
///
/// `utxoState` is the SUBLEDGERS accumulator: the original UTxO minus what
/// earlier sub-transactions spent, plus their outputs. The Dijkstra apply path
/// runs the same tests; Phase 1 runs them too so that mempool admission, which
/// is Phase 1 only, refuses such a batch. The top level's own "in the original
/// UTxO" test (`Utxo.hs:393`) is Rule 2's `InputNotFound`.
pub(super) fn dijkstra_batch_input_checks(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    node_network: Option<dugite_primitives::network::NetworkId>,
    errors: &mut Vec<ValidationError>,
) {
    use dugite_primitives::transaction::TransactionInput;
    use std::collections::BTreeSet;

    let mut spent: HashSet<TransactionInput> = HashSet::new();
    let mut created: HashSet<TransactionInput> = HashSet::new();
    for sub in &tx.body.sub_transactions {
        let not_original: BTreeSet<&TransactionInput> = sub
            .inputs
            .iter()
            .chain(sub.reference_inputs.iter())
            .filter(|input| utxo_set.lookup(input).is_none())
            .collect();
        let not_current: BTreeSet<&TransactionInput> = sub
            .inputs
            .iter()
            .filter(|input| {
                if created.contains(*input) {
                    false
                } else {
                    spent.contains(*input) || utxo_set.lookup(input).is_none()
                }
            })
            .collect();
        for (set, against) in [
            (&not_original, "the original UTxO"),
            (&not_current, "the UTxO after earlier sub-transactions"),
        ] {
            if !set.is_empty() {
                errors.push(ValidationError::DijkstraBatchBadInputs {
                    rule: "SubBadInputsUTxO",
                    inputs: set.iter().map(|i| i.to_string()).collect(),
                    against,
                });
            }
        }
        if let Some(net) = node_network {
            sub_tx_network_checks(sub, net, errors);
        }
        // SUBUTXO changes the accumulator only for an `is_valid = true`
        // transaction (`Rules/SubUtxo.hs:266-279`: `if isValid then ...
        // updateUTxOStateNoFees ... else pure utxoState`). Under `false` no
        // level spends anything, so no level can double-spend.
        if !tx.is_valid {
            continue;
        }
        for input in &sub.inputs {
            created.remove(input);
            spent.insert(input.clone());
        }
        for index in 0..sub.outputs.len() {
            created.insert(TransactionInput {
                transaction_id: sub.tx_id,
                index: index as u32,
            });
        }
    }
    let double_spent: BTreeSet<&TransactionInput> = tx
        .body
        .inputs
        .iter()
        .filter(|input| spent.contains(*input))
        .collect();
    if !double_spent.is_empty() {
        errors.push(ValidationError::DijkstraBatchBadInputs {
            rule: "BadInputsUTxO",
            inputs: double_spent.iter().map(|i| i.to_string()).collect(),
            against: "the UTxO after the sub-transactions",
        });
    }
}

/// A sub-transaction's network tests in SUBUTXO, in Haskell's order.
/// cardano-ledger a88b60bdcf32, `Rules/SubUtxo.hs:259-263`:
///
/// ```haskell
/// netId <- liftSTS $ asks networkId
/// runTestOnSignal $ Shelley.validateWrongNetwork netId allOutputs
/// runTestOnSignal $ Shelley.validateWrongNetworkWithdrawal netId txBody
/// runTestOnSignal $ validateWrongNetworkInDirectDeposit netId txBody
/// runTestOnSignal $ Alonzo.validateWrongNetworkInTxBody netId txBody
/// ```
///
/// The withdrawal test is what keeps two reward addresses of one credential
/// (`f0‖h` and `f1‖h`) out of a batch: `validateBatchWithdrawals` keys by
/// address. Each failure carries the offending set, as Haskell's do.
fn sub_tx_network_checks(
    sub: &dugite_primitives::transaction::SubTransaction,
    net: dugite_primitives::network::NetworkId,
    errors: &mut Vec<ValidationError>,
) {
    use dugite_primitives::network::NetworkId;
    let expected_id: u8 = if net == NetworkId::Mainnet { 1 } else { 0 };
    // The whole low nibble is the network; only 0 and 1 are networks.
    let wrong_header = |bytes: &[u8]| bytes.first().is_some_and(|h| h & 0x0F != expected_id);
    let wrong_outputs: Vec<String> = sub
        .outputs
        .iter()
        .filter(|o| o.address.ledger_network().is_some_and(|n| n != net))
        .map(|o| to_hex_bytes(&o.address.to_bytes()))
        .collect();
    let wrong_withdrawals: Vec<String> = sub
        .withdrawals
        .keys()
        .filter(|a| wrong_header(a))
        .map(|a| to_hex_bytes(a))
        .collect();
    let wrong_deposits: Vec<String> = sub
        .direct_deposits
        .keys()
        .filter(|a| wrong_header(a))
        .map(|a| to_hex_bytes(a))
        .collect();
    let wrong_body: Vec<String> = sub
        .network_id
        .filter(|id| *id != expected_id)
        .map(|id| vec![id.to_string()])
        .unwrap_or_default();
    for (rule, items) in [
        ("SubWrongNetwork", wrong_outputs),
        ("SubWrongNetworkWithdrawal", wrong_withdrawals),
        ("SubWrongNetworkInDirectDeposit", wrong_deposits),
        ("SubWrongNetworkInTxBody", wrong_body),
    ] {
        if !items.is_empty() {
            errors.push(ValidationError::DijkstraSubWrongNetwork {
                rule,
                sub_tx: sub.tx_id.to_hex(),
                expected: net,
                items,
            });
        }
    }
}

/// Dijkstra `validateBatchWithdrawals` (#1507). cardano-ledger a88b60bdcf32,
/// `Rules/Utxo.hs:252-283`, run in the top-level UTXO at `Utxo.hs:404` (a88b60bdcf32; at the 95b369053fd3 pin it is
/// `Rules/Entities.hs:368`):
///
/// ```haskell
/// -- | For each account, the total withdrawals across the entire batch should not exceed the original account balance.
/// -- Unregistered accounts are treated as having 0 balance.
/// validateBatchWithdrawals accounts tx =
///   let allWithdrawals =
///         Map.unionsWith (<>) $
///           unWithdrawals (tx ^. bodyTxL . withdrawalsTxBodyL)
///             : [ unWithdrawals $ subTx ^. bodyTxL . withdrawalsTxBodyL
///               | subTx <- OMap.elems $ tx ^. bodyTxL . subTransactionsTxBodyL ]
///       badWithdrawals = Map.mapMaybeWithKey
///           (\acctAddr withdrawn -> let balance = getAccountBalance acctAddr
///               in if withdrawn > balance
///                    then Just Mismatch {mismatchSupplied = withdrawn, mismatchExpected = balance}
///                    else Nothing)
///           allWithdrawals
///    in failureOnNonEmptyMap badWithdrawals WithdrawalsExceedAccountBalance
/// ```
///
/// `accounts` is the account state before the transaction (`Utxo.hs:373`). The
/// map is keyed by reward address, the balance looked up by its credential. It
/// is a UTXO predicate, so it runs for both `is_valid` tags. Skipped when the
/// caller has no account state (`None`), the convention of every other
/// account-reading predicate.
pub(super) fn dijkstra_batch_withdrawals(
    tx: &Transaction,
    reward_accounts: Option<&imbl::HashMap<Hash32, dugite_primitives::value::Lovelace>>,
    errors: &mut Vec<ValidationError>,
) {
    // A withdrawal key that is not an account address (not 29 bytes with
    // header E0/E1/F0/F1) is refused outright, at any level and any amount,
    // zero included: Haskell cannot even decode it. It never gets an entry in
    // the per-credential map below, so it can neither pass as a zero
    // withdrawal nor collide with a real account's key. This runs whether or
    // not the caller has account state.
    let levels = || {
        std::iter::once(&tx.body.withdrawals)
            .chain(tx.body.sub_transactions.iter().map(|s| &s.withdrawals))
    };
    for withdrawals in levels() {
        for addr in withdrawals.keys() {
            if dijkstra_account_key(addr).is_none() {
                errors.push(ValidationError::WithdrawalKeyNotAnAccount {
                    key: to_hex_bytes(addr),
                });
            }
        }
    }
    let Some(accounts) = reward_accounts else {
        return;
    };
    // The account checks below are ENTITIES', which runs only for a `Phase2Valid`
    // top level (cardano-ledger 95b369053fd3, `Rules/Ledger.hs:423`, else branch
    // L466). An `is_valid = false` transaction withdraws nothing.
    if !tx.is_valid {
        return;
    }
    // `validateWithdrawalsAgainstOriginalAccounts` (cardano-ledger 95b369053fd3,
    // `Rules/Entities.hs:291`; normal mode `checkNonLegacy`, L364-374, via
    // `categorizeWithdrawals`, `State/Account.hs:236-262`): a TOP-LEVEL withdrawal
    // whose account is absent from the ORIGINAL accounts fails with
    // `WithdrawalAccountsMissingFromOriginal`, a zero withdrawal included. An
    // account a sub-transaction registered is not in the original accounts, so the
    // top level cannot withdraw from it (#1523). Fail closed in both modes.
    let missing_from_original: Vec<(String, u64)> = tx
        .body
        .withdrawals
        .iter()
        .filter(|(addr, _)| {
            dijkstra_account_key(addr).is_some_and(|key| !accounts.contains_key(&key))
        })
        .map(|(addr, amount)| (to_hex_bytes(addr), amount.0))
        .collect();
    if !missing_from_original.is_empty() {
        errors.push(ValidationError::ConwayWithdrawalsMissingAccounts {
            missing: missing_from_original,
        });
    }
    // Summed per CREDENTIAL, not per address. Haskell keys by address, and
    // two addresses of one credential differ only in the network nibble, so
    // one of them always fails the network test. Keying by credential means
    // such aliasing can never sum past the balance even where that test does
    // not run (a caller with no configured network).
    let mut all: BTreeMap<Hash32, (&Vec<u8>, u128)> = BTreeMap::new();
    for withdrawals in levels() {
        for (addr, amount) in withdrawals {
            let Some(key) = dijkstra_account_key(addr) else {
                continue; // refused above
            };
            let entry = all.entry(key).or_insert((addr, 0));
            entry.1 += amount.0 as u128;
        }
    }
    let exceeded: Vec<(String, u64, u64)> = all
        .into_iter()
        .filter_map(|(key, (addr, withdrawn))| {
            let balance = accounts.get(&key).map(|l| l.0).unwrap_or(0);
            (withdrawn > balance as u128).then(|| {
                (
                    to_hex_bytes(addr),
                    withdrawn.min(u64::MAX as u128) as u64,
                    balance,
                )
            })
        })
        .collect();
    if !exceeded.is_empty() {
        errors.push(ValidationError::WithdrawalsExceedAccountBalance { exceeded });
    }
}

// ---------------------------------------------------------------------------
// Helper: pool metadata hash size cap (Haskell `PoolMedataHashTooBig`)
// ---------------------------------------------------------------------------

/// `true` when Haskell's POOL rule refuses the metadata hash with `PoolMedataHashTooBig`
/// (`Shelley/Rules/Pool.hs` L245-250, cardano-ledger 8af7a3a915): more than
/// `hashSize HASH` = 32 bytes, once `restrictPoolMetadataHash` holds. That is
/// `pv > ProtVer 4 0` (`Shelley/SoftForks.hs`), which compares the minor version too: 4.1 is
/// restricted, 4.0 is not.
pub(crate) fn is_pool_metadata_hash_too_big(
    metadata_hash_bytes: &[u8],
    protocol_version: (u64, u64),
) -> bool {
    protocol_version > (4, 0) && metadata_hash_bytes.len() > 32
}

// ---------------------------------------------------------------------------
/// Walk a `TransactionMetadatum` looking for `Bytes` or `Text`
/// leaves that exceed `max_size_bytes` UTF-8 bytes. Mirrors Haskell's
/// `decodeMetadatum` enforcement
/// (`libs/cardano-ledger-core/src/Cardano/Ledger/Metadata.hs`) which fires
/// on any oversize leaf at any depth.
///
/// Iterative: metadata can nest about 16,000 levels (Haskell has no depth limit), and
/// a recursive walk would overflow a 2 MiB worker stack.
fn metadatum_has_oversize_leaf(
    datum: &dugite_primitives::transaction::TransactionMetadatum,
    max_size_bytes: usize,
) -> bool {
    use dugite_primitives::transaction::TransactionMetadatum as M;
    let mut stack = vec![datum];
    while let Some(node) = stack.pop() {
        match node {
            M::Int(_) => {}
            M::Bytes(b) => {
                if b.len() > max_size_bytes {
                    return true;
                }
            }
            M::Text(t) => {
                if t.len() > max_size_bytes {
                    return true;
                }
            }
            M::List(items) => stack.extend(items.iter()),
            M::Map(entries) => {
                for (k, v) in entries {
                    stack.push(k);
                    stack.push(v);
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Helper: Byron output attribute size cap (Haskell `OutputBootAddrAttrsTooBig`)
// ---------------------------------------------------------------------------

/// Return the zero-based indices of every output whose address is a
/// Byron/bootstrap address whose `bootstrapAddressAttrsSize` exceeds the
/// 64-byte cap, or whose Byron payload cannot be decoded at all.
///
/// Reference: Haskell `validateOutputBootAddrAttrsTooBig` in
/// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Utxo.hs` (cardano-ledger
/// rev 95b369053fd3, L546-562):
///
/// ```text
/// ∀ ( _ ↦ (a,_)) ∈ txoutstxb, a ∈ Addrbootstrap → bootstrapAttrsSize a ≤ 64
/// ```
///
/// `bootstrapAddressAttrsSize` (`Cardano/Ledger/Address.hs` L332-339) is the HD
/// payload's content length plus the unknown attributes' content lengths, NOT
/// the length of the serialized attribute map: see
/// `ByronAddressPayload::bootstrap_attrs_size`.
///
/// Applies to all eras Shelley+. Non-Byron outputs are not subject to it.
///
/// A Byron output whose payload does not decode is FLAGGED, not passed. In
/// Haskell such an output cannot exist (an `Addr` is only ever built by
/// `decodeBootstrapAddress`, which rejects it, so the block never reaches
/// this rule). Every address dugite decodes from the wire is already strict
/// (`Address::from_bytes`), so reaching `None` here means a hand-built or
/// injected value: refuse it rather than measuring it as "small enough".
pub(super) fn output_boot_addr_attrs_too_big_indices(
    outputs: &[dugite_primitives::transaction::TransactionOutput],
) -> Vec<usize> {
    let mut bad = Vec::new();
    for (idx, output) in outputs.iter().enumerate() {
        if let dugite_primitives::address::Address::Byron(byron) = &output.address {
            match byron.bootstrap_attrs_size() {
                Some(size) if size <= 64 => {}
                _ => bad.push(idx),
            }
        }
    }
    bad
}

// ---------------------------------------------------------------------------
// Witness signature verification (Rule 14)
// ---------------------------------------------------------------------------

trait HasWitnessFields {
    fn vkey(&self) -> &[u8];
    fn signature(&self) -> &[u8];
}

impl HasWitnessFields for dugite_primitives::transaction::VKeyWitness {
    fn vkey(&self) -> &[u8] {
        &self.vkey
    }
    fn signature(&self) -> &[u8] {
        &self.signature
    }
}

// NOTE: BootstrapWitness does NOT implement HasWitnessFields.
// Byron extended public keys are 64 bytes; the 32-byte guard in
// `verify_single_witness` would fire and return None (silent accept) for
// every bootstrap witness. Bootstrap witnesses use `verify_bootstrap_witnesses`
// instead. See F1 in the 2026-05-19 security audit (#546).

fn verify_single_witness<W: HasWitnessFields>(
    witness: &W,
    tx_hash_bytes: &[u8],
) -> Option<ValidationError> {
    let vkey = witness.vkey();
    let sig = witness.signature();
    // Pre-flight: enforce Ed25519 wire sizes (32-byte key, 64-byte sig) BEFORE
    // any crypto. Haskell's `rawDeserialiseVerKeyDSIGN` fails hard for non-32-byte
    // keys, returning `InvalidWitness`. We must never silently accept malformed
    // witnesses — that would let a fabricated 1-byte vkey satisfy a required-signer
    // check without any cryptographic verification (D2/D9 class, audit #544;
    // same class as #537).
    //
    // Bootstrap witnesses (Byron; 32-byte public_key + 32-byte chain_code) take
    // the separate `verify_bootstrap_witnesses` path (#546 F1) and are never
    // dispatched here — `HasWitnessFields` is intentionally not impl'd on
    // `BootstrapWitness`.
    //
    // `expect_size` is the uniform helper from `size_check.rs`; all crypto-input
    // length checks in the validation layer go through it.
    if let Err(e) = expect_size("vkey", vkey.len(), 32) {
        return Some(e);
    }
    if let Err(e) = expect_size("signature", sig.len(), 64) {
        return Some(e);
    }
    // Inline defense-in-depth: even after the pre-flight above, the crypto call
    // must not receive wrong-size inputs if this function is ever invoked through
    // a future call path that bypasses the pre-flight.
    debug_assert_eq!(
        vkey.len(),
        32,
        "vkey must be exactly 32 bytes at crypto site"
    );
    debug_assert_eq!(sig.len(), 64, "sig must be exactly 64 bytes at crypto site");
    // A key that is not a valid curve point is not a DECODE failure in Haskell
    // (`rawDeserialiseVerKeyDSIGN` only checks the length); the witness simply
    // does not verify, so it is reported like a bad signature.
    let verifies = dugite_crypto::keys::PaymentVerificationKey::from_bytes(vkey)
        .is_ok_and(|vk| vk.verify(tx_hash_bytes, sig).is_ok());
    if verifies {
        None
    } else {
        Some(invalid_witness_key(vkey, sig))
    }
}

/// The aggregation record for one vkey witness whose signature does not verify
/// (see [`ValidationError::InvalidWitnessKey`]). `vkey` is exactly 32 bytes
/// here (`expect_size` ran first).
fn invalid_witness_key(vkey: &[u8], sig: &[u8]) -> ValidationError {
    let mut key = [0u8; 32];
    key.copy_from_slice(vkey);
    ValidationError::InvalidWitnessKey {
        vkey: key,
        sort_key: *dugite_primitives::hash::blake2b_224(vkey).as_bytes(),
        tiebreak: *dugite_primitives::hash::blake2b_256(sig).as_bytes(),
        bootstrap: false,
    }
}

// ---------------------------------------------------------------------------
// Bootstrap witness (Byron) verification — F1 security audit 2026-05-19 (#546)
//
// Wire format (Shelley CDDL `bootstrap_witness`):
//   [ public_key : bytes .size 32   ; bwKey: raw Ed25519 public key
//   , signature  : bytes .size 64   ; bwSignature: standard Ed25519 detached sig
//   , chain_code : bytes .size 32   ; bwChainCode
//   , attributes : bytes            ; bwAttributes (CBOR AddrAttributes)
//   ]
//
// `public_key` is the 32-byte Ed25519 key, NOT a 64-byte extended key. The
// 64-byte Byron XPub is `public_key (32) || chain_code (32)` and is used ONLY
// to derive the address root for the binding check — never for signature
// verification.
//
// Haskell references (IntersectMBO/cardano-ledger,
// libs/cardano-ledger-core/src/Cardano/Ledger/Keys/Bootstrap.hs):
//   - `verifyBootstrapWit` → `verifySignedDSIGN (bwKey w) txbodyHash (bwSig w)`
//     where `bwKey` is the 32-byte `VKey` passed directly to Ed25519
//     `crypto_sign_ed25519_verify_detached` (chain code unused).
//   - `bootstrapWitKeyHash` → `blake2b_224(sha3_256(prefix || bwKey(32) ||
//     bwChainCode(32) || bwAttributes))`, prefix `0x83 00 82 00 58 40` (the
//     CBOR of `Address' (ATVerKey, VerKeyASD xpub, attrs)`).
// ---------------------------------------------------------------------------

/// First protocol version whose decoder requires a 32-byte bootstrap chain code.
const BOOTSTRAP_CHAIN_CODE_SIZE_PV: u64 = 12;

/// First protocol version at which `maxValSize` is a protocol parameter
/// (Alonzo). Below it the output-value size limit is the fixed Allegra/Mary
/// constant.
const ALONZO_MIN_PV: u64 = 5;

/// Allegra/Mary `maxValSize`, hard-coded in `validateOutputTooBigUTxO`.
const ALLEGRA_MARY_MAX_VAL_SIZE: u64 = 4000;

/// Verify one Byron bootstrap witness (structural + signature check).
///
/// Step 1: Pre-flight: vkey must be 32 bytes, sig 64 bytes, and (from PV 12
/// only) chain_code 32 bytes.
/// Step 2: Ed25519 verify over `tx_hash_bytes` using the 32-byte `vkey` directly.
///
/// Byron-input coverage is handled by `check_byron_input_witnesses`.
fn verify_single_bootstrap_witness(
    bw: &dugite_primitives::transaction::BootstrapWitness,
    tx_hash_bytes: &[u8],
    pv_major: u64,
) -> Option<ValidationError> {
    let vkey = &bw.vkey;
    let sig = &bw.signature;
    let chain_code = &bw.chain_code;

    // Pre-flight structural check — mirrors Haskell CBOR fixed-size decode.
    // `public_key` is 32 bytes (raw Ed25519 key); `signature` is 64 bytes.
    if vkey.len() != 32 || sig.len() != 64 {
        return Some(ValidationError::InvalidWitnessSignature(format!(
            "bootstrap: malformed witness: vkey={} bytes (expected 32), sig={} bytes (expected 64)",
            vkey.len(),
            sig.len(),
        )));
    }
    // `instance DecCBOR ChainCode` (Keys/Bootstrap.hs, cardano-ledger
    // f649f975) enforces 32 bytes only under `whenDecoderVersionAtLeast
    // (natVersion @12)`; below that any length decodes, and the witness is
    // judged by its signature and its address-root hash alone.
    if pv_major >= BOOTSTRAP_CHAIN_CODE_SIZE_PV && chain_code.len() != 32 {
        return Some(ValidationError::InvalidWitnessSignature(format!(
            "bootstrap: malformed chain_code: {} bytes (expected 32)",
            chain_code.len(),
        )));
    }

    // Ed25519 verify using the 32-byte public key directly (the chain code is
    // not part of signature verification — only address-root derivation).
    let verifies = dugite_crypto::keys::PaymentVerificationKey::from_bytes(vkey)
        .is_ok_and(|vk| vk.verify(tx_hash_bytes, sig).is_ok());
    if verifies {
        return None;
    }
    // `Ord BootstrapWitness = comparing bootstrapWitKeyHash`: the Byron address
    // root the witness rebuilds, from the 64-byte XPub (key || chain code).
    let xpub: Vec<u8> = vkey.iter().chain(chain_code.iter()).copied().collect();
    let mut key = [0u8; 32];
    key.copy_from_slice(vkey);
    Some(ValidationError::InvalidWitnessKey {
        vkey: key,
        sort_key: compute_bootstrap_root(&xpub, &bw.attributes).unwrap_or([0u8; 28]),
        tiebreak: [0u8; 32],
        bootstrap: true,
    })
}

/// Compute the Byron address root from bootstrap witness fields.
///
/// `root = blake2b_224(sha3_256(CBOR([addrtype=0, [0, vkey64], attrs_cbor])))`
///
/// Matches Haskell `bootstrapKeyHash` in `cardano-ledger-shelley`.
///
/// `attrs_cbor` are the raw CBOR bytes of the address attribute map as
/// stored in the `BootstrapWitness.attributes` field.
pub(crate) fn compute_bootstrap_root(vkey64: &[u8], attrs_cbor: &[u8]) -> Option<[u8; 28]> {
    use sha3::Digest as _;

    // Haskell hard-codes the prefix `"\131\00\130\00\88\64"`
    // (`bootstrapWitKeyHash`, Keys/Bootstrap.hs): array(3), uint(0), array(2),
    // uint(0), bytes(64). The `0x58 0x40` length is a CONSTANT, not the length
    // of what follows, so a chain code that is not 32 bytes (decodable before
    // PV 12) is hashed under the same prefix.
    let mut buf = Vec::with_capacity(8 + vkey64.len() + attrs_cbor.len());
    buf.extend_from_slice(&[0x83, 0x00, 0x82, 0x00, 0x58, 0x40]);
    buf.extend_from_slice(vkey64);
    buf.extend_from_slice(attrs_cbor); // attrs verbatim

    let sha3_hash = sha3::Sha3_256::digest(&buf);
    let root = dugite_primitives::hash::blake2b_224(&sha3_hash[..]);
    Some(*root.as_bytes())
}

/// Extract the 28-byte root from a Byron address, by the strict ledger decode
/// (`ByronAddress::decode`): the CRC-protected `[tag24(bytes), crc]` envelope
/// and the `[root(28), attributes, addrType]` body.
///
/// `None` means the payload is not a Byron address at all. There is no
/// bare-inner-payload fallback: Haskell only ever builds a bootstrap address
/// through `decodeBootstrapAddress`, so an unwrapped body is not an address.
fn extract_byron_address_root(
    byron: &dugite_primitives::address::ByronAddress,
) -> Option<[u8; 28]> {
    byron.decode().map(|p| p.root)
}

/// `bootstrapWitKeyHash` for every structurally valid bootstrap witness.
///
/// cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/Keys/Bootstrap.hs`: the hash is
/// `blake2b_224(sha3_256(prefix || vkey || chain_code || attributes))`, NOT
/// `blake2b_224(vkey)`. It is the Byron address root the witness rebuilds.
fn bootstrap_witness_key_hashes(tx: &Transaction) -> HashSet<Hash28> {
    tx.witness_set
        .bootstrap_witnesses
        .iter()
        // The chain-code length is NOT a filter here: below PV 12 any length
        // decodes and hashes (see `verify_single_bootstrap_witness`), and from
        // PV 12 a bad length is already a rejection on its own.
        .filter(|bw| bw.vkey.len() == 32 && bw.signature.len() == 64)
        .filter_map(|bw| {
            // The Byron address root is derived from the 64-byte XPub =
            // public_key (32) || chain_code (32).
            let xpub: Vec<u8> = bw
                .vkey
                .iter()
                .chain(bw.chain_code.iter())
                .copied()
                .collect();
            compute_bootstrap_root(&xpub, &bw.attributes).map(Hash28::from_bytes)
        })
        .collect()
}

/// The PROVIDED witness key-hash set of `validateNeededWitnesses`:
/// `keyHashWitnessesTxWits`
/// (`libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs` L538-544, same pin):
///
/// ```haskell
/// Set.map witVKeyHash (txWits ^. addrTxWitsL)
///   `Set.union` Set.map bootstrapWitKeyHash (txWits ^. bootAddrTxWitsL)
/// ```
///
/// i.e. `blake2b_224(vkey)` for every vkey witness UNION `bootstrapWitKeyHash`
/// for every bootstrap witness. Only exactly-32-byte vkeys are hashed (D9 /
/// audit #544: Haskell rejects other lengths at CBOR decode, so a fabricated
/// short key must never satisfy a requirement).
pub(crate) fn provided_witness_key_hashes(tx: &Transaction) -> HashSet<Hash28> {
    let mut provided: HashSet<Hash28> = tx
        .witness_set
        .vkey_witnesses
        .iter()
        .filter(|w| w.vkey.len() == 32) // only well-formed Ed25519 keys
        .map(|w| dugite_primitives::hash::blake2b_224(&w.vkey))
        .collect();
    provided.extend(bootstrap_witness_key_hashes(tx));
    provided
}

/// Every BYRON input (and Byron collateral input) must be covered by a
/// provided witness key hash equal to the input's Byron address root.
///
/// Haskell, same pin, `eras/shelley/impl/src/Cardano/Ledger/Shelley/UTxO.hs`
/// L216-227 (`inputAuthors` of `getShelleyWitsVKeyNeededNoGov`, folded over
/// `spendableInputsTxBodyF` which from Alonzo includes the collateral):
///
/// ```haskell
/// AddrBootstrap bootAddr ->
///   Set.insert (asWitness (bootstrapKeyHash bootAddr)) ans
/// ```
///
/// where `bootstrapKeyHash` is the raw Byron `addrRoot` bytes
/// (`Cardano/Ledger/Address.hs` L400-408). `validateNeededWitnesses`
/// (`Shelley/Rules/Utxow.hs` L412-423) fails only on
/// `Set.difference needed witsKeyHashes`, and `witsKeyHashes` is
/// `keyHashWitnessesTxWits` (see [`provided_witness_key_hashes`]). There is no
/// separate Byron predicate: the need is satisfied by EITHER witness kind,
/// by exactly one equality, `hash == addrRoot`:
///
/// * a vkey witness whose `blake2b_224(vkey)` equals the root (this is what
///   preprod's synthetic Byron addresses use; #1259), or
/// * a bootstrap witness whose `bootstrapWitKeyHash` (the root rebuilt from
///   vkey, chain code and attributes) equals the root.
///
/// Extra bootstrap witnesses that do NOT bind to any Byron input are LEGAL:
/// Alonzo/Babbage UTXOW (`alonzoStyleWitness`) has no "every bootstrap
/// witness must match an input" predicate — witnesses only contribute their
/// key hashes to the `provided` set (`needed ⊆ provided`), and
/// `validateVerifiedWits` checks only the Ed25519 signature. Legacy
/// Daedalus-compatible wallets routinely attach BOTH a vkey witness and a
/// bootstrap witness for the same key when spending from SHELLEY addresses;
/// the previous wrong-direction check falsely rejected two confirmed mainnet
/// txs during the v2.0.4 soak (432b916e…/e1f29011…, blocks 9,074,761/
/// 9,075,213 — all-Shelley inputs + a redundant bootstrap witness).
pub(crate) fn check_byron_input_witnesses(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> Vec<ValidationError> {
    use dugite_primitives::address::Address;
    let mut errors = Vec::new();
    let provided = provided_witness_key_hashes(tx);
    let mut reported: HashSet<[u8; 28]> = HashSet::new();
    let mut unreadable: HashSet<Vec<u8>> = HashSet::new();

    for input in tx.body.inputs.iter().chain(tx.body.collateral.iter()) {
        if let Some(output) = utxo_set.lookup(input) {
            if let Address::Byron(ref byron) = output.address {
                match extract_byron_address_root(byron) {
                    Some(root_bytes) => {
                        // `needed` is a SET in Haskell: one failure per root.
                        if !provided.contains(&Hash28::from_bytes(root_bytes))
                            && reported.insert(root_bytes)
                        {
                            errors.push(ValidationError::MissingInputWitness(
                                root_bytes
                                    .iter()
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<String>(),
                            ));
                        }
                    }
                    // FAIL CLOSED. Haskell demands the witness for
                    // `bootstrapKeyHash bootAddr` of EVERY bootstrap input and
                    // no unreadable bootstrap address exists there. Skipping
                    // the input would make it spendable with an empty witness
                    // set, so the unreadable entry demands a witness that no
                    // transaction can supply: its "root" is unknown, and the
                    // marker is not a 28-byte key hash.
                    None => {
                        let marker = format!(
                            "unparseable-byron-address:{}",
                            byron
                                .payload
                                .iter()
                                .take(64)
                                .map(|b| format!("{b:02x}"))
                                .collect::<String>()
                        );
                        if unreadable.insert(byron.payload.clone()) {
                            errors.push(ValidationError::MissingInputWitness(marker));
                        }
                    }
                }
            }
        }
    }
    errors
}

/// Verify the Ed25519 signature of every bootstrap witness over `tx_hash_bytes`:
/// the bootstrap half of `Shelley.validateVerifiedWits`. A Dijkstra
/// sub-transaction's own UTXOW runs it over the sub-transaction's id
/// (`Dijkstra/Rules/SubUtxow.hs:240`, cardano-ledger 95b369053fd3).
pub(crate) fn verify_bootstrap_witness_signatures(
    tx: &Transaction,
    tx_hash_bytes: &[u8],
    pv_major: u64,
) -> Vec<ValidationError> {
    tx.witness_set
        .bootstrap_witnesses
        .iter()
        .filter_map(|bw| verify_single_bootstrap_witness(bw, tx_hash_bytes, pv_major))
        .collect()
}

/// Verify all bootstrap witnesses in a transaction (signature) and the
/// Byron-input witness coverage.
fn verify_bootstrap_witnesses(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    tx_hash_bytes: &[u8],
    pv_major: u64,
) -> Vec<ValidationError> {
    let mut errors = verify_bootstrap_witness_signatures(tx, tx_hash_bytes, pv_major);
    errors.extend(check_byron_input_witnesses(tx, utxo_set));
    errors
}

#[cfg(feature = "parallel-verification")]
fn verify_witness_signatures<W: HasWitnessFields + Sync>(
    witnesses: &[W],
    tx_hash_bytes: &[u8],
) -> Vec<ValidationError> {
    use rayon::prelude::*;
    // A thread that has the large-decode permit (a validation keeps it for the rest of its
    // judgement) checks the signatures itself: the pool's workers may all be phase-2 items
    // that wait for that permit, and this thread would wait for them. Same errors in the same
    // order either way. It costs little: a tx of 16 KiB has room for about 160 signatures.
    if dugite_uplc::big_decode::held_by_this_thread() {
        return witnesses
            .iter()
            .filter_map(|w| verify_single_witness(w, tx_hash_bytes))
            .collect();
    }
    witnesses
        .par_iter()
        .filter_map(|w| verify_single_witness(w, tx_hash_bytes))
        .collect()
}

#[cfg(not(feature = "parallel-verification"))]
fn verify_witness_signatures<W: HasWitnessFields>(
    witnesses: &[W],
    tx_hash_bytes: &[u8],
) -> Vec<ValidationError> {
    witnesses
        .iter()
        .filter_map(|w| verify_single_witness(w, tx_hash_bytes))
        .collect()
}

// ---------------------------------------------------------------------------
// Phase-1 rule execution
// ---------------------------------------------------------------------------

/// Run all core Phase-1 rules that are independent of Plutus scripts.
///
/// Rules that require the Plutus-script context (11, 12) are handled in the
/// caller (`validate_transaction_with_pools`) which invokes the `collateral`
/// and `scripts` modules. Results are accumulated in `errors`.
///
/// Returns `input_value` (sum of ADA across all resolved inputs) so the caller
/// can pass it to the value-conservation check without re-scanning inputs.
#[allow(clippy::too_many_arguments)] // validation entry point needs full context
pub(super) fn run_phase1_rules(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    params: &ProtocolParameters,
    current_slot: u64,
    tx_size: u64,
    registered_pools: Option<&dyn super::Contains<Hash28>>,
    current_epoch: Option<u64>,
    node_network: Option<dugite_primitives::network::NetworkId>,
    stake_key_deposits: Option<&imbl::HashMap<Hash32, u64>>,
    reward_accounts: Option<&imbl::HashMap<Hash32, dugite_primitives::value::Lovelace>>,
    errors: &mut Vec<ValidationError>,
) {
    let body = &tx.body;

    // The certificate and governance rules (DELEGS/CERTS/POOL/GOV) run only for
    // an `is_valid = true` transaction; UTXOW, UTXO and UTXOS run for both tags.
    // Each predicate below that belongs to the first group is gated on this. See
    // the note in `validate_transaction_with_pools` for the Haskell source, and
    // `ValidationError::runs_only_for_valid_tx` for the classification of every
    // failure.
    let cert_gov_rules_run = tx.is_valid;

    // Did every input resolve to a UTxO?
    //
    // #1030 item 1: the precondition for the checks that need input VALUES
    // (Rule 3 conservation) or input ADDRESSES (Rule 9b witness completeness).
    // Those two used to be gated on `errors.is_empty()`, which conflated "this
    // check cannot be computed" with "something else already went wrong" and so
    // shortened the reported failure list on any multi-failure transaction.
    // Haskell's `?!` never short-circuits, so all applicable failures reach
    // MsgRejectTx.
    //
    // Only the Dijkstra batch balance (Rule 3) asks it. Before Dijkstra Rule 3, and Rule
    // 9b in every era, go over the inputs that exist, as Haskell does.
    //
    // Deliberately NARROW: only the variants that mean a UTxO lookup did not
    // produce an entry. `ValueNotConserved` is not here — it is a RESULT of this
    // check, not a precondition for it.
    //
    // `spend_input_missing` is reported SEPARATELY from the error list because the
    // bad-inputs failure is one `BadInputsUTxO` over spend ∪ collateral ∪ reference
    // (see Rule 2): the list entry alone cannot say whether a SPEND input was among
    // the missing ones, and only a missing spend input blocks that balance. A
    // missing collateral or reference input never did, and still does not.
    fn inputs_resolved(errors: &[ValidationError], spend_input_missing: bool) -> bool {
        !spend_input_missing
            && !errors
                .iter()
                .any(|e| matches!(e, ValidationError::NoInputs))
    }

    // ------------------------------------------------------------------
    // Rule 1: Must have at least one input
    // ------------------------------------------------------------------
    if body.inputs.is_empty() {
        errors.push(ValidationError::NoInputs);
    }

    // ------------------------------------------------------------------
    // Rule 1b: No duplicate inputs
    //
    // Haskell semantic is protocol-version gated:
    //
    // PV < 9 (Alonzo/Babbage): `decodeSet` routes through the lenient path
    //   (`Set.fromList`), which silently deduplicates.  No `BabbageUtxoPredFailure`
    //   constructor for duplicate inputs exists, so Haskell accepts such txs.
    //   Real mainnet Babbage blocks contain transactions with duplicate spend
    //   inputs encoded in a plain CBOR array (e.g. tx 5ca83e21… at epoch 484,
    //   slot 123728795, PV8) — Haskell silently dedups and accepts.
    //
    // PV >= 9 (Conway+): `decodeSetEnforceNoDuplicates` hard-fails at the
    //   binary layer.  We mirror that by surfacing `DuplicateInput` at
    //   Phase-1 time (the net effect is the same rejection).
    //
    // Reference: `cardano-ledger-binary` `decodeSet` / `decodeSetEnforceNoDuplicates`
    //   (Cardano.Ledger.Binary.Decoding.Coders), and the absence of a
    //   DuplicateInput constructor in `AlonzoUtxoPredFailure` / `BabbageUtxoPredFailure`.
    // ------------------------------------------------------------------
    {
        let mut seen = HashSet::new();
        for input in &body.inputs {
            // PV < 9 (Alonzo/Babbage): Haskell `Set.fromList` silently dedups —
            // no rejection.  PV >= 9 (Conway+): hard-fail mirrors
            // `decodeSetEnforceNoDuplicates`.
            if !seen.insert(input) && params.protocol_version_major >= 9 {
                errors.push(ValidationError::DuplicateInput(input.to_string()));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1c: Auxiliary data hash / auxiliary data consistency
    //
    // Sub-rule 1c.i: presence/absence consistency.
    // Sub-rule 1c.ii: when both are present, verify the content hash.
    //   The declared hash must equal blake2b_256(raw_aux_cbor).
    //   We can only verify this when raw_cbor bytes were preserved from
    //   the wire (set by the serialization layer); locally-constructed
    //   transactions with raw_cbor=None skip the content check.
    // ------------------------------------------------------------------
    match (&body.auxiliary_data_hash, &tx.auxiliary_data) {
        (Some(_), None) => {
            errors.push(ValidationError::AuxiliaryDataHashWithoutData);
        }
        (None, Some(_)) => {
            errors.push(ValidationError::AuxiliaryDataWithoutHash);
        }
        (Some(declared_hash), Some(aux_data)) => {
            // Content-hash verification: only when raw CBOR bytes are available.
            if let Some(ref raw_cbor) = aux_data.raw_cbor {
                let computed = dugite_primitives::hash::blake2b_256(raw_cbor);
                if computed != *declared_hash {
                    // Haskell: `Mismatch { mismatchSupplied = mdh,
                    // mismatchExpected = hashTxAuxData md' }` — the DECLARED
                    // hash is "supplied", the recomputed one is "expected".
                    errors.push(ValidationError::AuxiliaryDataHashMismatch {
                        declared: declared_hash.to_hex(),
                        computed: computed.to_hex(),
                    });
                }
            }
        }
        (None, None) => {} // Both absent — OK
    }

    // ------------------------------------------------------------------
    // Rule 1c.iii: InvalidMetadata, for a metadata leaf over 64 bytes (Allegra on) and for a
    // malformed Plutus script (Alonzo on)
    //
    // The scripts are what the predicate is about (`validateMetadata`, `Shelley/Rules/Utxow.hs`
    // L438-453 of cardano-ledger 11.2.4, for both values of `isValid`): see
    // `malformed_auxiliary_scripts`. Shelley's `validateTxAuxData` is `True`, Allegra's and Mary's
    // only forces the native scripts, which are decoded here.
    //
    // The leaves are refused by Haskell's decoder. Per Haskell `decodeMetadatum` in
    // `libs/cardano-ledger-core/src/Cardano/Ledger/Metadata.hs`, the
    // decoder enforces a 64-byte cap on every `Bytes` and `Text` leaf
    // when `dv > natVersion @2` (Allegra and later — Conway included):
    //
    // ```haskell
    // when (checkSizes && Prim.sizeofByteArray ba > 64) $
    //   decodeError "bytes .size (0..64): bytestring exceeds 64 bytes"
    // when (checkSizes && TF.lengthWord8 x > 64) $
    //   decodeError "text .size (0..64): text exceeds 64 bytes"
    // ```
    //
    // Kept here as well, for a transaction that did not come through dugite's decoder.
    // PV >= 3 means Allegra+ (decoder version > 2).
    // ------------------------------------------------------------------
    if let Some(aux) = &tx.auxiliary_data {
        let pv = params.protocol_version_major;
        let mut labels: Vec<u64> = Vec::new();
        if pv >= 3 {
            let oversize = |datum: &_| metadatum_has_oversize_leaf(datum, 64);
            let bad = aux.metadata.iter().filter(|(_, datum)| oversize(datum));
            labels.extend(bad.map(|(label, _)| *label));
        }
        // Without a hash in the body that is the only failure (L446-447).
        let malformed_scripts = match body.auxiliary_data_hash {
            Some(_) => super::scripts::malformed_auxiliary_scripts(aux, pv),
            None => Vec::new(),
        };
        if !(labels.is_empty() && malformed_scripts.is_empty()) {
            errors.push(ValidationError::InvalidMetadata {
                labels,
                malformed_scripts,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 1d: Era gating
    // ------------------------------------------------------------------
    super::conway::check_era_gating(params, body, errors);

    // ------------------------------------------------------------------
    // Rule 1e: Pool retirement epoch must satisfy currentEpoch < e <= currentEpoch + eMax
    //
    // Per Haskell's POOL rule
    // (`eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Pool.hs`, lines 308-323):
    //
    // ```haskell
    // (cEpoch < e && e <= limitEpoch)
    //   ?! injectFailure (StakePoolRetirementWrongEpochPOOL
    //        Mismatch{supplied=e, expected=cEpoch}     -- RelGT
    //        Mismatch{supplied=e, expected=limitEpoch} -- RelLTEQ
    //   )
    // ```
    //
    // where `limitEpoch = cEpoch + eMax`. Lower bound is STRICT
    // (retirement must be at least one epoch in the future). dugite
    // historically only checked the upper bound — the lower bound
    // check below catches `e <= cEpoch` (retirement scheduled in the
    // past or current epoch). Skipped when `current_epoch` is not
    // provided (mempool admission without epoch context).
    // ------------------------------------------------------------------
    if let Some(epoch) = current_epoch.filter(|_| cert_gov_rules_run) {
        for cert in &body.certificates {
            if let Certificate::PoolRetirement {
                epoch: retirement_epoch,
                ..
            } = cert
            {
                let max_epoch = epoch.saturating_add(params.e_max);
                if *retirement_epoch > max_epoch {
                    errors.push(ValidationError::PoolRetirementTooLate {
                        retirement_epoch: *retirement_epoch,
                        current_epoch: epoch,
                        e_max: params.e_max,
                        max_epoch,
                    });
                } else if *retirement_epoch <= epoch {
                    errors.push(ValidationError::PoolRetirementTooEarly {
                        retirement_epoch: *retirement_epoch,
                        current_epoch: epoch,
                    });
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1f: Conway stake registration deposit must match key_deposit
    //
    // Per Haskell's Conway DELEG rule: `ConwayStakeRegistration` carries
    // an inline deposit amount that must equal `keyDeposit` from the
    // current protocol parameters. The three combined register+delegate
    // certificates (`RegStakeDeleg` tag 11, `VoteRegDeleg` tag 12,
    // `RegStakeVoteDeleg` tag 13) decode in Haskell to the SAME
    // `ConwayRegDelegCert` constructor and go through the identical
    // `checkDepositAgainstPParams` check unconditionally — the delegatee
    // shape (pool/DRep/both) does not change the deposit predicate.
    // Failure name: `IncorrectDepositDELEG` (PV 9-10) / `DepositIncorrectDELEG`
    // (PV >= 11); dugite surfaces both under `StakeRegistrationDepositMismatch`.
    //
    // Reference: `Conway.Rules.Deleg.conwayDelegTransition` (issue #785).
    // ------------------------------------------------------------------
    if params.protocol_version_major >= 9 && cert_gov_rules_run {
        for cert in &body.certificates {
            let deposit = match cert {
                Certificate::ConwayStakeRegistration { deposit, .. } => Some(deposit),
                Certificate::RegStakeDeleg { deposit, .. } => Some(deposit),
                Certificate::RegStakeVoteDeleg { deposit, .. } => Some(deposit),
                Certificate::VoteRegDeleg { deposit, .. } => Some(deposit),
                _ => None,
            };
            if let Some(deposit) = deposit {
                if deposit.0 != params.key_deposit.0 {
                    errors.push(ValidationError::StakeRegistrationDepositMismatch {
                        declared: deposit.0,
                        expected: params.key_deposit.0,
                    });
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1g: Conway stake deregistration refund must match stored deposit
    //
    // Per Haskell's Conway DELEG rule (`conwayStakeDeregDeposit`):
    // `ConwayStakeDeregistration` (UnRegCert, certificate tag 8) carries an
    // explicit refund amount that must equal the deposit paid at registration
    // time (stored per-credential in `stake_key_deposits`). This ensures
    // correct refunds even if `keyDeposit` has changed via governance.
    //
    // Haskell's `ConwayUnRegCert` branch binds `mAccountState` and, when the
    // credential is NOT registered, binds `Nothing` and SKIPS the
    // refund-mismatch check entirely — only `StakeKeyNotRegisteredDELEG`
    // fires for an unregistered credential (issue #811). Mirror that: only
    // compare when the credential IS present in `stake_key_deposits`;
    // otherwise there is nothing to compare against and no error is raised
    // here (the not-registered predicate, if any, is raised elsewhere).
    //
    // This check applies only in Conway (protocol >= 9) where the new
    // certificate tag is used.  Pre-Conway `StakeDeregistration` (tag 1)
    // implicitly refunds `key_deposit` without carrying an explicit amount.
    // ------------------------------------------------------------------
    if params.protocol_version_major >= 9 && cert_gov_rules_run {
        // A credential registered EARLIER IN THIS TRANSACTION was stored with
        // `ppKeyDeposit` (`registerConwayAccount stakeCred ppKeyDepositCompact`,
        // `Conway/Rules/Deleg.hs` L238-239), so that is the refund its
        // deregistration must declare. Value conservation refunds that amount.
        //
        // A credential deregistered earlier in the transaction is no longer
        // registered, so a second deregistration has no account to compare with
        // (`mAccountState` is `Nothing`, L241-245) and only
        // `StakeKeyNotRegisteredDELEG` fires for it.
        let mut registered_in_tx: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        let mut deregistered_in_tx: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        for cert in &body.certificates {
            match cert {
                Certificate::StakeRegistration(c)
                | Certificate::ConwayStakeRegistration { credential: c, .. }
                | Certificate::RegStakeDeleg { credential: c, .. }
                | Certificate::RegStakeVoteDeleg { credential: c, .. }
                | Certificate::VoteRegDeleg { credential: c, .. } => {
                    let key = c.to_typed_hash32();
                    deregistered_in_tx.remove(&key);
                    registered_in_tx.insert(key);
                }
                Certificate::StakeDeregistration(c) => {
                    let key = c.to_typed_hash32();
                    registered_in_tx.remove(&key);
                    deregistered_in_tx.insert(key);
                }
                _ => {}
            }
            if let Certificate::ConwayStakeDeregistration { credential, refund } = cert {
                let key = credential.to_typed_hash32();
                let stored = if registered_in_tx.remove(&key) {
                    Some(params.key_deposit.0)
                } else if deregistered_in_tx.contains(&key) {
                    None
                } else {
                    stake_key_deposits.and_then(|m| m.get(&key).copied())
                };
                deregistered_in_tx.insert(key);
                if let Some(expected) = stored {
                    if refund.0 != expected {
                        errors.push(ValidationError::StakeDeregistrationRefundMismatch {
                            declared: refund.0,
                            expected,
                        });
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1h: Pool cost must meet minimum pool cost (Haskell `StakePoolCostTooLowPOOL`)
    //
    // Per Haskell's POOL rule (Shelley spec, Figure 14): every pool registration
    // certificate must declare a cost >= `minPoolCost` from the current protocol
    // parameters.  This check applies to all pool registrations regardless of
    // whether the pool is new or re-registering.
    //
    // Reference: Haskell `StakePoolCostTooLowPOOL` in
    // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Pool`.
    // ------------------------------------------------------------------
    for cert in body.certificates.iter().filter(|_| cert_gov_rules_run) {
        if let Certificate::PoolRegistration(pool_params) = cert {
            // Dijkstra's POOL rule has no such failure (`Dijkstra/Rules/Pool.hs`): a cost under
            // the minimum counts as the minimum for the rewards.
            if params.protocol_version_major < 12 && pool_params.cost.0 < params.min_pool_cost.0 {
                errors.push(ValidationError::StakePoolCostTooLow {
                    actual: pool_params.cost.0,
                    minimum: params.min_pool_cost.0,
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1h1a: Pool margin must be a valid rational in [0, 1]
    //
    // Not a POOL predicate: `Shelley/Rules/Pool.hs` (cardano-ledger
    // f649f975) has no margin failure. The margin is a `UnitInterval`, and its
    // decoder rejects a denominator of 0 or a ratio above 1, so a transaction
    // carrying one never decodes. It is therefore a property of the decoded
    // transaction, checked for either `is_valid` tag.
    // ------------------------------------------------------------------
    for cert in &body.certificates {
        if let Certificate::PoolRegistration(pool_params) = cert {
            let denom = pool_params.margin.denominator;
            let numer = pool_params.margin.numerator;
            if denom == 0 || numer > denom {
                errors.push(ValidationError::PoolMarginInvalid {
                    numerator: numer,
                    denominator: denom,
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1h2: Pool metadata hash must not exceed 32 bytes
    //          (Haskell `PoolMedataHashTooBig`, Alonzo+)
    //
    // Not a decode failure: `pmHash` decodes at any length, and before
    // protocol version 4.1 a longer hash is valid.
    //
    // Reference: Haskell `PoolMedataHashTooBig` in
    // `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Pool.hs`.
    // ------------------------------------------------------------------
    for cert in body.certificates.iter().filter(|_| cert_gov_rules_run) {
        if let Certificate::PoolRegistration(pool_params) = cert {
            if let Some(meta) = &pool_params.pool_metadata {
                let bytes = &meta.hash;
                let pv = (params.protocol_version_major, params.protocol_version_minor);
                if is_pool_metadata_hash_too_big(bytes, pv) {
                    errors.push(ValidationError::PoolMedataHashTooBig {
                        pool: pool_params.operator.to_hex(),
                        hash_size: bytes.len(),
                    });
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 1i-pre: Pool reward account must be exactly 29 bytes
    //             (D8 of security audit #544)
    //
    // A pool reward account is always exactly 29 bytes: 1 header byte followed
    // by a 28-byte (Blake2b-224) credential hash. Haskell's `checkPoolParams`
    // deserialises the raw bytes as an `Addr` via `deserialiseFromRawBytes
    // AsShelleyAddress`, which fails hard on any other length. This check runs
    // unconditionally — no `network_id` in the tx body is required.
    // ------------------------------------------------------------------
    for cert in &body.certificates {
        if let Certificate::PoolRegistration(pool_params) = cert {
            if pool_params.reward_account.len() != 29 {
                errors.push(ValidationError::InvalidRewardAccount(format!(
                    "pool reward account must be exactly 29 bytes, got {}",
                    pool_params.reward_account.len()
                )));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 2: All inputs must exist in the UTxO set
    //
    // At PV < 9 the wire decoder does not dedup the raw `Vec` of inputs —
    // only the Conway decoder (PV >= 9) uses `read_set_strict` (see Rule
    // 1b above). Haskell decodes pre-Conway TxIn lists via `Set.fromList`,
    // silently collapsing physical duplicates BEFORE the existence check
    // and the ADA/multi-asset conservation sums. Failing to mirror this
    // double-counts a duplicated spend input's value and produces a false
    // `ValueNotConserved` on historically-valid mainnet Babbage txs (e.g.
    // `fixtures/tx-5ca83e21.hex`, issue #786). Iterate the DISTINCT inputs
    // at PV < 9; at PV >= 9 iterate the wire order as-is — Rule 1b already
    // emits `DuplicateInput` there and gates Rules 3/3b off via
    // `errors.is_empty()`, so no double-count can reach the conservation
    // checks. The wire `body.inputs` Vec itself is never mutated (its raw
    // order is required for hashing/serialization).
    // ------------------------------------------------------------------
    let distinct_inputs: Vec<&dugite_primitives::transaction::TransactionInput> =
        if params.protocol_version_major < 9 {
            let mut seen = HashSet::new();
            body.inputs.iter().filter(|i| seen.insert(*i)).collect()
        } else {
            body.inputs.iter().collect()
        };

    // Rule 2 / 2b / 9 (missing part): ONE `BadInputsUTxO` over every input the
    // transaction names that is absent from the UTxO.
    //
    // Haskell reports a single failure carrying the SET of all missing inputs
    // (cardano-ledger-conway 1.24.0.1, rev 95b369053fd3):
    //
    //   Shelley/Rules/Utxo.hs:468-476
    //     validateBadInputsUTxO utxo inputs =
    //       failureOnNonEmptySet badInputs BadInputsUTxO
    //       where badInputs = Set.filter (`Map.notMember` unUTxO utxo) inputs
    //   Alonzo  (Alonzo/Rules/Utxo.hs:523-526, 544-546)
    //     inputsAndCollateral = txins txb ∪ collateral txb
    //     runTest $ Shelley.validateBadInputsUTxO utxo inputsAndCollateral
    //   Babbage (Babbage/Rules/Utxo.hs:364, 388-390; Conway reuses it through
    //            `babbageUtxoValidation`, Conway/Rules/Utxo.hs:250-254)
    //     allInputs = txBody ^. allInputsTxBodyF
    //       -- inputs ∪ collateral ∪ reference (Babbage/TxBody.hs:230-235)
    //     runTest $ Shelley.validateBadInputsUTxO utxo allInputs
    //
    // Shelley / Allegra / Mary check the spend inputs only: their bodies carry no
    // collateral or reference field, so the union below degenerates to the spend
    // set for them (the decoders never populate the other two).
    //
    // A bare `runTest`: not gated on scripts, redeemers or `isValid`. The
    // collateral-specific predicates (`feesOK`) ARE gated on a non-empty redeemer
    // map and see `Map.restrictKeys utxo collateral`, which silently drops a
    // missing input, so they can never be what reports it. dugite used to look
    // collateral up only inside `check_collateral`, which runs for Plutus
    // transactions, so a native-script (or script-free) transaction naming an
    // absent collateral input was accepted.
    //
    // The failure is a `Set TxIn`, so an input that is both spent and named as
    // collateral (or reference) appears ONCE, and the members are ordered by
    // `(TxId bytes, index)`. Emitting one failure per missing input, as dugite
    // did, put several `BadInputsUTxO` items in the reply where cardano-node
    // sends one.
    //
    // The verdict is unchanged (any missing input rejects the transaction). What
    // still differs by input KIND is the effect on the OTHER rules: only a missing
    // SPEND input blocks the Dijkstra batch balance through `inputs_resolved`; a
    // missing collateral or reference input never did. `spend_input_missing` carries that
    // distinction now that the list entry no longer does.
    let mut input_value: u128 = 0;
    let mut spend_input_missing = false;
    let mut missing_inputs: std::collections::BTreeSet<
        &dugite_primitives::transaction::TransactionInput,
    > = std::collections::BTreeSet::new();
    for input in distinct_inputs.iter().copied() {
        match utxo_set.lookup(input) {
            Some(output) => {
                input_value += output.value.coin.0 as u128;
            }
            None => {
                spend_input_missing = true;
                missing_inputs.insert(input);
            }
        }
    }
    for input in body.collateral.iter() {
        if utxo_set.lookup(input).is_none() {
            missing_inputs.insert(input);
        }
    }
    // Rule 3b below used to run with a missing REFERENCE input pending, because that
    // failure was raised later (Rule 9). It must stay reachable when the ONLY failure
    // so far is a bad-inputs set made solely of reference inputs.
    let only_reference_inputs_missing = {
        let before = missing_inputs.len();
        for input in body.reference_inputs.iter() {
            if utxo_set.lookup(input).is_none() {
                missing_inputs.insert(input);
            }
        }
        before == 0 && !missing_inputs.is_empty()
    };
    if !missing_inputs.is_empty() {
        errors.push(ValidationError::BadInputsUTxO(
            missing_inputs.into_iter().cloned().collect(),
        ));
    }

    // ------------------------------------------------------------------
    // Per-proposal deposit validation (Haskell `ProposalDepositIncorrect`)
    //
    // Each governance proposal's inline deposit must exactly match the current
    // `gov_action_deposit` protocol parameter. Conway+ only.
    //
    // Reference: Haskell `ProposalDepositIncorrect` in
    // `cardano-ledger-conway:Cardano.Ledger.Conway.Rules.Gov`.
    // ------------------------------------------------------------------
    if params.protocol_version_major >= 9 && cert_gov_rules_run {
        for proposal in &body.proposal_procedures {
            if proposal.deposit != params.gov_action_deposit {
                errors.push(ValidationError::ProposalDepositIncorrect {
                    declared: proposal.deposit.0,
                    expected: params.gov_action_deposit.0,
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 3: ADA value conservation
    // consumed = Σ(inputs) + Σ(withdrawals) + Σ(refunds)
    // produced = Σ(outputs) + fee + Σ(deposits) + proposal_deposits + donation
    //
    // Not gated on `errors.is_empty()`, nor on every input being there.
    //
    // Haskell's STS `?!` never short-circuits within a rule body, so every
    // applicable predicate failure accumulates and all of them reach
    // `MsgRejectTx`. An `errors.is_empty()` gate silently shortens that list:
    // a `ProposalDepositIncorrect` raised immediately above — which has nothing
    // to do with whether ADA conservation can be computed — used to suppress the
    // conservation failure entirely. The verdict never diverged (both
    // implementations reject), but a client parsing the reason saw fewer causes
    // than cardano-node reports.
    //
    // A spending input that is not in the UTxO counts for nothing: consumed is
    // `sumUTxO (txInsFilter utxo inputs)` (cardano-ledger 8af7a3a915
    // `Mary/UTxO.hs:72-81`), so a tx that balances only with it gets this failure
    // behind `BadInputsUTxO` (measured on cardano-node 11.2.4). `input_value` and
    // `consumed_assets` are sums over the inputs found.
    // ------------------------------------------------------------------
    //
    // Dijkstra (#1507): consumed and produced are summed over the top-level
    // transaction and every sub-transaction, against the original UTxO
    // (`Rules/Utxo.hs:406-407`); see `dijkstra_batch_balance`. A sub-transaction
    // is never balanced on its own. The reported consumed and produced are the
    // whole batch's, as `ValueNotConservedUTxO` carries them (`Utxo.hs:333-338`):
    // `outputs` is produced minus the fee, so `outputs + fee` is produced.
    //
    // Before it, in Haskell's order: the sub-transactions' input tests
    // (SUBLEDGERS) and the top level's double-spend test.
    //
    // A phase-2-invalid Dijkstra transaction only pays its collateral, and nothing asks whether
    // the rest of it balances (cardano-ledger 12.0.1 `Rules/Utxo.hs:386-401`; Conway checks both).
    if tx.era >= Era::Dijkstra {
        dijkstra_batch_input_checks(tx, utxo_set, node_network, errors);
        dijkstra_batch_withdrawals(tx, reward_accounts, errors);
    }
    let dijkstra_balance =
        if tx.era >= Era::Dijkstra && tx.is_valid && inputs_resolved(errors, spend_input_missing) {
            Some(dijkstra_batch_balance(
                tx,
                utxo_set,
                params,
                registered_pools,
            ))
        } else {
            None
        };
    if tx.era >= Era::Dijkstra {
        if let Some(balance) = &dijkstra_balance {
            if balance.consumed != balance.produced {
                let fee = body.fee.0 as u128;
                errors.push(ValidationError::ValueNotConserved {
                    inputs: balance.consumed.min(u64::MAX as u128) as u64,
                    outputs: balance.produced.saturating_sub(fee).min(u64::MAX as u128) as u64,
                    fee: body.fee.0,
                    consumed: dugite_primitives::value::WideValue {
                        coin: balance.consumed,
                        multi_asset: Default::default(),
                    },
                    produced: dugite_primitives::value::WideValue {
                        coin: balance.produced,
                        multi_asset: Default::default(),
                    },
                });
            }
        }
    } else if !body.inputs.is_empty() {
        let output_value: u128 = body.outputs.iter().map(|o| o.value.coin.0 as u128).sum();
        let withdrawal_value: u128 = body.withdrawals.values().map(|l| l.0 as u128).sum();

        let (total_deposits, total_refunds) = super::conway::calculate_deposits_and_refunds(
            &body.certificates,
            params,
            registered_pools,
            stake_key_deposits,
        );

        // Proposal deposits (Conway governance) — use u128 to prevent mul overflow
        let proposal_deposits =
            body.proposal_procedures.len() as u128 * params.gov_action_deposit.0 as u128;

        // Treasury donation (Conway)
        let donation = body.donation.map(|d| d.0 as u128).unwrap_or(0);

        let consumed = input_value + withdrawal_value + total_refunds as u128;
        let produced = output_value
            + body.fee.0 as u128
            + total_deposits as u128
            + proposal_deposits
            + donation;

        // Native tokens: consumed = inputs + the minted (positive) part of `mint`;
        // produced = outputs + the burned part. Summed in `u128`: Haskell's quantities
        // are unbounded `Integer`s and a sum that wrapped would flip the verdict
        // (some on-chain bundles hold near-`u64::MAX` quantities). Computed only when
        // some token can be involved, so an ADA-only transaction costs nothing extra.
        let (consumed_assets, produced_assets) = if !body.mint.is_empty()
            || has_multi_assets_in_tx(tx, utxo_set)
        {
            let mut consumed_assets: WideAssets = BTreeMap::new();
            let mut produced_assets: WideAssets = BTreeMap::new();
            // Same PV<9 dedup as Rule 2 above: a duplicated spend input's
            // bundle is counted once, matching Haskell's `Set.fromList`
            // decode (issue #786).
            for input in distinct_inputs.iter().copied() {
                if let Some(output) = utxo_set.lookup(input) {
                    add_assets(&mut consumed_assets, &output.value.multi_asset);
                }
            }
            for (policy, assets) in &body.mint {
                for (name, qty) in assets {
                    let side = if *qty > 0 {
                        &mut consumed_assets
                    } else {
                        &mut produced_assets
                    };
                    *side.entry((*policy, name.clone())).or_insert(0) += qty.unsigned_abs() as u128;
                }
            }
            for output in &body.outputs {
                add_assets(&mut produced_assets, &output.value.multi_asset);
            }
            (consumed_assets, produced_assets)
        } else {
            Default::default()
        };
        // A `Value` holds no zero quantity: two bundles are equal by what they hold.
        let (mut consumed_assets, mut produced_assets) = (consumed_assets, produced_assets);
        consumed_assets.retain(|_, q| *q != 0);
        produced_assets.retain(|_, q| *q != 0);

        // ONE failure for the whole imbalance, carrying both full `Value`s
        // (Haskell `validateValueNotConservedUTxO`, `Shelley/Rules/Utxo.hs:513-526`;
        // `getConsumedMaryValue` / `conwayProducedValue`: inputs + refunds +
        // withdrawals + minted vs outputs + fee + deposits + donation + burned).
        if consumed != produced || consumed_assets != produced_assets {
            let to_value = |coin: u128, assets: &WideAssets| wide_value(coin, assets);
            errors.push(ValidationError::ValueNotConserved {
                inputs: consumed.min(u64::MAX as u128) as u64,
                outputs: output_value.min(u64::MAX as u128) as u64,
                fee: body.fee.0,
                consumed: to_value(consumed, &consumed_assets),
                produced: to_value(produced, &produced_assets),
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 3b: Multi-asset conservation
    // ------------------------------------------------------------------
    //
    // Non-Dijkstra: folded into Rule 3 above (Haskell has ONE
    // `ValueNotConservedUTxO` for the whole `Value`). Dijkstra (#1507): over every
    // level, from the same batch balance as Rule 3.
    if tx.era >= Era::Dijkstra {
        if let (true, Some(balance)) = (
            errors.is_empty() || (only_reference_inputs_missing && errors.len() == 1),
            &dijkstra_balance,
        ) {
            if let Some(((policy, _asset), balance)) =
                balance.assets.iter().find(|(_, qty)| **qty != 0)
            {
                errors.push(ValidationError::MultiAssetNotConserved {
                    policy: policy.to_hex(),
                    input_side: if *balance > 0 { *balance } else { 0 },
                    output_side: if *balance < 0 {
                        balance.unsigned_abs() as i128
                    } else {
                        0
                    },
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 3c: Every minting policy must have a matching script
    // ------------------------------------------------------------------
    if !body.mint.is_empty() {
        // The same available set Rule 9b uses (witness scripts plus the reference
        // scripts of spending and reference inputs, and in Dijkstra the native
        // reference scripts on sub-transaction inputs): one definition, so the
        // two rules cannot drift.
        //
        // Every policy without a script is named, as Haskell's one set of missing
        // scripts holds it with those of the other purposes: a policy ID is a needed
        // script hash (cardano-ledger 8af7a3a915: `Mary/UTxO.hs:102-111`,
        // `Alonzo/UTxO.hs:403-410`, `Conway/UTxO.hs:62-73`, `Dijkstra/UTxO.hs:187-197`),
        // reported by `validateMissingScripts` (`Shelley/Rules/Utxow.hs:389-399`) and,
        // from Babbage on, `babbageMissingScripts` (`Babbage/Rules/Utxow.hs:208-223`).
        let available_script_hashes = collect_available_script_hashes(tx, utxo_set);

        for policy in body.mint.keys() {
            if !available_script_hashes.contains(policy) {
                tracing::debug!(
                    policy = %policy.to_hex(),
                    "Minting policy without matching script in witness set, spending inputs, or reference inputs"
                );
                errors.push(ValidationError::MissingScriptWitness(policy.to_hex()));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 4: Fee >= minimum (base + ref-script + ex-unit costs)
    // ------------------------------------------------------------------
    let min_fee = compute_min_fee(tx, utxo_set, params, tx_size);
    if body.fee.0 < min_fee.0 {
        errors.push(ValidationError::FeeTooSmall {
            minimum: min_fee.0,
            actual: body.fee.0,
        });
    }

    // ------------------------------------------------------------------
    // Rule 5: All outputs >= minimum UTxO value
    //
    // Haskell's `getMinCoinTxOut` is defined PER-ERA (issue #919) — dugite
    // previously applied the Babbage/Conway serialized-size formula
    // unconditionally in every era, producing false `OutputTooSmall`
    // rejections on real Shelley/Allegra/Mary mainnet transactions (the
    // Alonzo genesis `ada_per_utxo_byte` is seeded into `ProtocolParameters`
    // at node startup regardless of the chain's current era). See
    // `ProtocolParameters::min_coin_for_output` for the full per-era
    // dispatch (Shelley/Allegra flat, Mary scaled deposit, Alonzo per-word,
    // Babbage/Conway+ per-serialized-byte).
    //
    // The serialized size is only meaningful (and only computed) for the
    // Babbage/Conway+ branch. When `raw_cbor` is unavailable (the output
    // was constructed in-memory rather than decoded from the wire) fall
    // back to re-encoding the output via dugite's own CBOR encoder to get
    // its exact size, instead of a fixed floor — which under-estimates
    // (and thus under-charges the minimum for) any multi-asset or
    // datum/script-ref carrying output (issue #810).
    // ------------------------------------------------------------------
    for (output_index, output) in body.outputs.iter().enumerate() {
        let has_datum_hash = matches!(output.datum, OutputDatum::DatumHash(_));
        let output_size_bytes = if params.protocol_version_major >= 7 {
            match &output.raw_cbor {
                Some(cbor) => cbor.len() as u64,
                None => dugite_serialization::encode_transaction_output(output).len() as u64,
            }
        } else {
            0
        };
        let min_utxo = params.min_coin_for_output(&output.value, has_datum_hash, output_size_bytes);
        if output.value.coin.0 < min_utxo.0 {
            errors.push(ValidationError::OutputTooSmall {
                minimum: min_utxo.0,
                actual: output.value.coin.0,
                output_index,
            });
        }
    }

    // Haskell's `validateOutputTooSmallUTxO` (Babbage/Rules/Utxo.hs) folds
    // over `allSizedOutputsTxBodyF` — the regular outputs PLUS the
    // collateral-return output — so `collateral_return` is subject to the
    // SAME per-era minimum and feeds the same `BabbageOutputTooSmallUTxO`
    // wire failure (tx-zoo 18d pins this on the wire; before this check
    // dugite accepted a below-minimum return output Haskell rejects).
    // Collateral return only exists at Babbage+ (PV >= 7), where the
    // serialized-size formula applies unconditionally.
    if params.protocol_version_major >= 7 {
        if let Some(col_ret) = &body.collateral_return {
            let has_datum_hash = matches!(col_ret.datum, OutputDatum::DatumHash(_));
            let output_size_bytes = match &col_ret.raw_cbor {
                Some(cbor) => cbor.len() as u64,
                None => dugite_serialization::encode_transaction_output(col_ret).len() as u64,
            };
            let min_utxo =
                params.min_coin_for_output(&col_ret.value, has_datum_hash, output_size_bytes);
            if col_ret.value.coin.0 < min_utxo.0 {
                errors.push(ValidationError::OutputTooSmall {
                    minimum: min_utxo.0,
                    actual: col_ret.value.coin.0,
                    output_index: super::COLLATERAL_RETURN_OUTPUT_INDEX,
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 5a: Output value CBOR size <= max_val_size
    //
    // Haskell measures the serialised `Value` of EVERY output, an ADA-only one
    // included (cardano-ledger-conway 1.24.0.1, rev 95b369053fd3):
    //
    //   Alonzo/Rules/Utxo.hs:433-445
    //     validateOutputTooBigUTxO pp outputs =
    //       failureOnNonEmpty outputsTooBig OutputTooBigUTxO
    //       where
    //         maxValSize = pp ^. ppMaxValSizeL
    //         protVer = pp ^. ppProtocolVersionL
    //         outputsTooBig = F.foldl' accum [] outputs
    //         accum ans txOut =
    //           let v = txOut ^. valueTxOutL
    //               serSize = fromIntegral $ BSL.length $ serialize (pvMajor protVer) v
    //            in if serSize > maxValSize then ... : ans else ans
    //   Babbage/Rules/Utxo.hs:399-404 (Conway reuses `babbageUtxoValidation`)
    //     let allSizedOutputs = txBody ^. allSizedOutputsTxBodyF
    //     let allOutputs = fmap sizedValue allSizedOutputs
    //     {-   ∀ txout ∈ allOuts txb, serSize (getValue txout) ≤ maxValSize pp   -}
    //     runTest $ Alonzo.validateOutputTooBigUTxO pp allOutputs
    //   Allegra/Rules/Utxo.hs:216-218, 254-265 (Allegra and Mary share it)
    //     -- MaxValSize = 4000 ; BSL.length (serialize version v) > maxValSize
    //
    // `allSizedOutputsTxBodyF` appends the collateral-return output
    // (Babbage/TxBody.hs:241-246) at every Babbage/Conway PV, so it is measured
    // too. `MaryValue`'s `EncCBOR` writes a value with no multi-asset part as a
    // bare `Coin` (Mary/Value.hs:354-362): a uint of 1, 2, 3, 5 or 9 bytes, so
    // `encode_value` (which already emits that) is the measured size. The
    // version argument cannot change the byte count on this path for any Mary+
    // PV. This is the SERIALISED size, not Alonzo's `Val.size` word count (used
    // by the min-UTxO formula): the two are different functions.
    //
    // The `max_val_size > 0` guard has no Haskell counterpart (`maxValSize = 0`
    // would reject every output). It is kept: dugite uses 0 for "no such
    // parameter" in the pre-Alonzo eras. The Mary era's own fixed 4000 limit
    // is a separate matter.
    // ------------------------------------------------------------------
    //
    // The limit is era-gated. Allegra and Mary (PV 3-4) hard-code
    // `maxValSize = 4000` (`Allegra/Rules/Utxo.hs` `validateOutputTooBigUTxO`,
    // reached by Mary through `EraRule "UTXO" MaryEra = Allegra.UTXO MaryEra`);
    // `maxValSize` becomes a protocol parameter only from Alonzo (PV >= 5,
    // `Alonzo/Rules/Utxo.hs` `ppMaxValSizeL`). Mary has no such parameter, so
    // the dugite field carries a default (5000) there that must not be used
    // (#1301).
    let max_val_size = if params.protocol_version_major < ALONZO_MIN_PV {
        Some(ALLEGRA_MARY_MAX_VAL_SIZE)
    } else if params.max_val_size > 0 {
        Some(params.max_val_size)
    } else {
        None
    };
    //
    // From Babbage (PV >= 7) Haskell checks `allOutputs`, the regular outputs
    // PLUS the collateral-return output (`Babbage/Rules/Utxo.hs` L398-404,
    // `allOutputs = fmap sizedValue allSizedOutputs` then
    // `Alonzo.validateOutputTooBigUTxO pp allOutputs`; `allSizedOutputsBabbageTxBodyF`,
    // `Babbage/TxBody.hs` L238-247, appends the collateral return). Conway
    // inherits it through `Babbage.babbageUtxoValidation`
    // (`Conway/Rules/Utxo.hs` L253). The rule is Phase-1 and is NOT gated on
    // `is_valid`: it runs in UTXO, before UTXOS ever looks at the tag. Same
    // gate as the min-UTxO collateral-return check above (#1387).
    // Integration of #1384/#1397 (era-gated limit, collateral return) with
    // #1349 (every output measured, ADA-only included; output index reported).
    if let Some(max_val_size) = max_val_size {
        let collateral_return = if params.protocol_version_major >= 7 {
            body.collateral_return
                .as_ref()
                .map(|o| (super::COLLATERAL_RETURN_OUTPUT_INDEX, o))
        } else {
            None
        };
        for (output_index, output) in body.outputs.iter().enumerate().chain(collateral_return) {
            let val_size = estimate_value_cbor_size(&output.value);
            if val_size > max_val_size {
                errors.push(ValidationError::OutputValueTooLarge {
                    maximum: max_val_size,
                    actual: val_size,
                    output_index,
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 5a2: Byron-output attribute size <= 64
    //          (Haskell `OutputBootAddrAttrsTooBig`, Shelley+)
    //
    // Per Haskell `validateOutputBootAddrAttrsTooBig` every output whose
    // address is a Byron/bootstrap address must have a
    // `bootstrapAddressAttrsSize` of 64 or less: the HD payload's content
    // length plus the unknown attributes' content lengths, with no CBOR
    // framing and no network magic (see `output_boot_addr_attrs_too_big_indices`).
    // Non-Byron outputs are not checked. Every offending output across the
    // transaction aggregates into a single predicate failure carrying the
    // output indices.
    //
    // From Babbage the check runs over `allOutputs`, the regular outputs PLUS
    // the collateral return: `Babbage/Rules/Utxo.hs` L399-407
    // (`runTestOnSignal $ Shelley.validateOutputBootAddrAttrsTooBig allOutputs`,
    // `allOutputs = fmap sizedValue allSizedOutputs`), with
    // `allSizedOutputsBabbageTxBodyF` (`Babbage/TxBody.hs` L238-247) appending
    // the collateral return; Conway inherits it via `Babbage.babbageUtxoValidation`.
    // It is a UTXO Phase-1 rule, so it is not gated on `is_valid`. Gate: the
    // Babbage UTXO rule, PV >= 7. The collateral return is reported under
    // `COLLATERAL_RETURN_OUTPUT_INDEX`, as `OutputTooSmall` reports it.
    //
    // Reference: Haskell `OutputBootAddrAttrsTooBig` in
    // `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Utxo.hs`.
    // ------------------------------------------------------------------
    {
        let mut oversized = output_boot_addr_attrs_too_big_indices(&body.outputs);
        if params.protocol_version_major >= 7 {
            if let Some(col_ret) = &body.collateral_return {
                if !output_boot_addr_attrs_too_big_indices(std::slice::from_ref(col_ret)).is_empty()
                {
                    oversized.push(super::COLLATERAL_RETURN_OUTPUT_INDEX);
                }
            }
        }
        if !oversized.is_empty() {
            errors.push(ValidationError::OutputBootAddrAttrsTooBig {
                oversized_outputs: oversized,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 5c: Unconditional output address network check
    //
    // Applies unconditionally using the node's configured network
    // (Haskell's `Globals.networkId`).  Every output address with a parseable
    // network tag must be on the node's network.
    //
    // Only enforced when `node_network` is provided.
    //
    // Reference: Haskell `validateWrongNetwork netId outputs`
    // (`Shelley/Rules/Utxo.hs` L481-495, cardano-ledger 95b369053fd3).
    //
    // * Shelley..Alonzo run it over `outputs`. From Babbage (PV >= 7) it runs
    //   over `allOutputs`, which appends the collateral return
    //   (`Babbage/Rules/Utxo.hs` `babbageUtxoValidation`, via
    //   `allSizedOutputsTxBodyF`; Conway reuses it). It is a UTXO rule and does
    //   not look at `is_valid`.
    // * `getNetwork` of a bootstrap address is not "none"
    //   (`Cardano/Ledger/Address.hs` L173-178): `Mainnet` unless the address's
    //   attributes carry a network magic (key 2), then `Testnet`
    //   (`Address::ledger_network`). A Byron output on a testnet therefore
    //   passes only when it carries the magic. One whose payload does not
    //   decode has no network here and is skipped (Haskell refuses it earlier,
    //   at transaction decode).
    // ------------------------------------------------------------------
    if let Some(expected_net) = node_network {
        // Haskell's `WrongNetwork Network (Set Addr)` carries the WHOLE set of
        // offending addresses, so collect them all rather than reporting the
        // first: a one-element answer is not the same predicate failure (#979).
        let collateral_return = if params.protocol_version_major >= 7 {
            body.collateral_return.as_ref()
        } else {
            None
        };
        let mut wrong_outputs: Vec<String> = Vec::new();
        let mut wrong_output_net = None;
        for output in body.outputs.iter().chain(collateral_return) {
            if let Some(addr_network) = output.address.ledger_network() {
                if addr_network != expected_net {
                    wrong_output_net = Some(addr_network);
                    wrong_outputs.push(to_hex_bytes(&output.address.to_bytes()));
                }
            }
        }
        if let Some(actual) = wrong_output_net {
            errors.push(ValidationError::WrongNetworkInOutput {
                expected: expected_net,
                actual,
                addresses: wrong_outputs,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 5d-pool: Pool registration reward account must be on the
    // node's configured network (Haskell `WrongNetworkPOOL`).
    //
    // Per Haskell `ShelleyPoolPredFailure::WrongNetworkPOOL` in
    // `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Pool.hs`,
    // gated on `hardforkAlonzoValidatePoolAccountAddressNetID pv`
    // (active for PV >= 5). Fires when the network ID embedded in the
    // pool registration's `account_address` (reward account) does not
    // match the node's network. Bit 0 of the reward account header
    // encodes the network: 0 = testnet, 1 = mainnet.
    // ------------------------------------------------------------------
    if let Some(expected_net) = node_network.filter(|_| cert_gov_rules_run) {
        if params.protocol_version_major >= 5 {
            for cert in &body.certificates {
                if let Certificate::PoolRegistration(pool_params) = cert {
                    if let Some(header) = pool_params.reward_account.first() {
                        let network_bit = header & 0x01;
                        let actual_net = if network_bit == 0 {
                            dugite_primitives::network::NetworkId::Testnet
                        } else {
                            dugite_primitives::network::NetworkId::Mainnet
                        };
                        if actual_net != expected_net {
                            errors.push(ValidationError::WrongNetworkPool {
                                expected: expected_net,
                                actual: actual_net,
                                pool_id: pool_params.operator.to_hex(),
                            });
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 5d: Unconditional withdrawal reward address network check
    //
    // Every withdrawal reward address must be on the node's configured
    // network (Haskell's `Globals.networkId`).
    // Bit 0 of the reward account header encodes the network:
    //   0 = testnet, 1 = mainnet.
    //
    // Reference: Haskell `WrongNetworkWithdrawal` in
    // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Utxow`.
    //
    // Dijkstra asks it in ENTITIES (cardano-ledger 12.0.1 `Rules/Entities.hs:284`), which does not
    // run for a phase-2-invalid transaction.
    // ------------------------------------------------------------------
    let withdraws = tx.is_valid || tx.era < Era::Dijkstra;
    if let Some(expected_net) = node_network.filter(|_| withdraws) {
        // As above: `WrongNetworkWithdrawal Network (Set RewardAccount)`
        // reports the whole set, not the first offender (#979).
        let mut wrong_accounts: Vec<String> = Vec::new();
        let mut wrong_wdrl_net = None;
        for reward_account in body.withdrawals.keys() {
            if let Some(header) = reward_account.first() {
                let network_bit = header & 0x01;
                let actual_net = if network_bit == 0 {
                    dugite_primitives::network::NetworkId::Testnet
                } else {
                    dugite_primitives::network::NetworkId::Mainnet
                };
                if actual_net != expected_net {
                    wrong_wdrl_net = Some(actual_net);
                    wrong_accounts.push(to_hex_bytes(reward_account));
                }
            }
        }
        if let Some(actual) = wrong_wdrl_net {
            errors.push(ValidationError::WrongNetworkWithdrawal {
                expected: expected_net,
                actual,
                accounts: wrong_accounts,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 5e: The body's declared network id must be the ledger's network
    //          (Haskell `WrongNetworkInTxBody`, Alonzo+)
    //
    // cardano-ledger 95b369053fd3,
    // `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxo.hs` L449-459:
    //
    //   validateWrongNetworkInTxBody netId txBody =
    //     case txBody ^. networkIdTxBodyL of
    //       SNothing -> pure ()
    //       SJust bid ->
    //         failureUnless (netId == bid) $
    //           WrongNetworkInTxBody Mismatch {mismatchSupplied = bid, mismatchExpected = netId}
    //
    // `netId` is `Globals.networkId`, the ledger's network. The UTXO rule runs
    // it right after `WrongNetwork` and `WrongNetworkWithdrawal` and before
    // `MaxTxSizeUTxO` (Alonzo `Utxo.hs` L566-576; Babbage `Utxo.hs` L411-421,
    // which Conway runs via `Babbage.babbageUtxoValidation`), hence its place
    // here. UTXO is not gated on `isValid`, so this runs for both tags. Only
    // Alonzo+ bodies carry a network id (key 15); earlier ones decode to `None`.
    //
    // This replaces two rules with no Haskell counterpart that compared the
    // body's network id with the OUTPUT addresses (`NetworkMismatch`) and with
    // pool reward accounts (`PoolRewardAccountWrongNetwork`). Haskell compares
    // each of those with the ledger's network only (`WrongNetwork`, Rule 5c;
    // `WrongNetworkPOOL`, Rule 5d-pool). Since `Network` has two values, any
    // disagreement between the body and an address means one of them differs
    // from the ledger's network, so the Haskell rules already refuse every tx
    // the old ones did, with Haskell's failures.
    // ------------------------------------------------------------------
    if let (Some(expected_net), Some(body_net)) = (node_network, body.network_id) {
        // The decoder admits only 0 and 1 (`read_network_id`), as Haskell's
        // `Network` decoder does.
        let supplied = if body_net == 0 {
            dugite_primitives::network::NetworkId::Testnet
        } else {
            dugite_primitives::network::NetworkId::Mainnet
        };
        if supplied != expected_net {
            errors.push(ValidationError::WrongNetworkInTxBody {
                expected: expected_net,
                supplied,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 6: Transaction size limit
    //
    // Haskell `validateMaxTxSizeUTxO` compares `sizeTxF`, which for Alonzo+
    // is `toCBORForSizeComputation` — the 3-element [body, wits, aux]
    // encoding WITHOUT the is_valid flag, i.e. full wire size − 1 — the
    // same measure as the fee size. Proven on-chain: mainnet slot
    // 94,062,660 carries a confirmed 16,385-wire-byte tx against
    // maxTxSize=16384 (wallets build to exactly the Haskell limit); using
    // the raw wire size falsely rejected it by one byte. db-sync/Koios
    // `tx_size` records the same wire−1 measure.
    // ------------------------------------------------------------------
    let haskell_tx_size = super::scripts::fee_tx_size(tx, tx_size);
    if haskell_tx_size > params.max_tx_size {
        errors.push(ValidationError::TxTooLarge {
            maximum: params.max_tx_size,
            actual: haskell_tx_size,
        });
    }

    // ------------------------------------------------------------------
    // Rule 7: TTL / validity-interval upper bound
    //
    // The bound is NOT the same in every era (IntersectMBO/cardano-ledger @
    // f649f9751074d2ab3de033fc3912f29c9862c1f5):
    //
    // * Shelley (PV 2) — `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Utxo.hs`
    //   L410-L423:
    //     validateTimeToLive txb slot = failureUnless (ttl >= slot) $ ExpiredUTxO ..
    //   i.e. the tx is valid at `slot == ttl` and expired only when `slot > ttl`.
    //   (The Haddock above it says "open interval ... strictly less"; the code,
    //   and the spec line `txttl txb >= slot` it cites, are what execute.)
    //
    // * Allegra and later (PV >= 3) — `eras/allegra/impl/src/Cardano/Ledger/
    //   Allegra/Scripts.hs` L502-L509 `inInterval`, called from
    //   `Allegra/Rules/Utxo.hs` L229-L237 `validateOutsideValidityIntervalUTxO`
    //   (reused unchanged by Mary, Alonzo L517-519, Babbage L358-359 and Conway
    //   L235-238): `ValidityInterval` is half open, so `slot < invalidHereafter`
    //   and the tx is OUT of its interval at `slot == invalidHereafter`.
    //
    // A Shelley `ttl` is decoded verbatim into Allegra's `invalidHereafter`
    // (no +1; `Allegra/TxBody.hs` L199-207 and `Translation.hs` L74-76), so the
    // same wire value is valid one slot longer under the Shelley rule. Neither
    // check reads the protocol version; the era is the rule type, and PV 2 is
    // exactly the Shelley era. Applying the Allegra bound to a Shelley tx
    // falsely rejects one whose ttl equals the block slot.
    // ------------------------------------------------------------------
    if let Some(ttl) = body.ttl {
        let shelley_era = params.protocol_version_major < 3;
        let expired = if shelley_era {
            current_slot > ttl.0
        } else {
            current_slot >= ttl.0
        };
        if expired {
            errors.push(ValidationError::TtlExpired {
                current_slot,
                ttl: ttl.0,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 8: Validity interval start
    // ------------------------------------------------------------------
    if let Some(start) = body.validity_interval_start {
        if current_slot < start.0 {
            errors.push(ValidationError::NotYetValid {
                current_slot,
                valid_from: start.0,
            });
        }
    }

    // ------------------------------------------------------------------
    // Rule 9: Reference inputs must exist and not overlap with regular inputs
    //
    // Disjointness (`inputs ∩ reference_inputs = ∅`) is enforced at phase-1
    // ONLY in the window 8 < PV < 11, exactly mirroring Haskell
    // `disjointRefInputs` (Babbage Rules/Utxo.hs, post-#5011):
    //
    //   when ( pvMajor > eraProtVerHigh @BabbageEra   -- (= 8)
    //            && pvMajor < natVersion @11 )
    //        (failureOnNonEmpty common BabbageNonDisjointRefInputs)
    //
    // - PV7/PV8 (Babbage itself): NO disjointness rule. Mainnet carries such
    //   txs (17 observed live at ep387, 2026-06-12) — enforcing here caused
    //   false phase-1 divergences on confirmed blocks.
    // - PV9/PV10 (Conway pre-Van-Rossem): rejected at phase-1
    //   (`BabbageNonDisjointRefInputs`).
    // - PV >= 11: Haskell PR #5011 (commit 44de8edc) RELAXED the rule:
    //   V1/V2/native accepted; the equivalent check moves into PlutusV3
    //   `TxInfo` translation as
    //   `ConwayContextError::ReferenceInputsNotDisjointFromInputs` (tag 15),
    //   surfaced as a phase-2 `BadTranslation`. See dugite issue #470.
    //
    // A MISSING reference input is reported with the other missing inputs as one
    // `BadInputsUTxO` in Rule 2 above; only the overlap check lives here.
    // ------------------------------------------------------------------
    if !body.reference_inputs.is_empty() {
        let pv_major = params.protocol_version_major;
        let input_set: HashSet<_> = body.inputs.iter().collect();
        for ref_input in &body.reference_inputs {
            if pv_major > 8 && pv_major < 11 && input_set.contains(ref_input) {
                errors.push(ValidationError::ReferenceInputOverlapsInput(
                    ref_input.to_string(),
                ));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 9c: Per-transaction reference-script size cap
    //          (Haskell `ConwayTxRefScriptsSizeTooBig`, Conway LEDGER rule)
    //
    // The total non-distinct reference-script size reachable from a
    // transaction's spending inputs AND reference inputs (the SAME
    // `txNonDistinctRefScriptsSize` primitive already used for the
    // CIP-0112 tiered ref-script FEE below) must not exceed a fixed
    // 200 KiB (204800 byte) per-transaction cap.
    //
    // Per Haskell `validateRefScriptSize`
    // (`eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Ledger.hs:456-471`):
    // `ppMaxRefScriptSizePerTxG` is a Conway-era CONSTANT (`200 * 1024`),
    // not a live protocol parameter until Dijkstra — so this is a fixed
    // threshold, not something read from `params`.
    //
    // This is a SEPARATE, additional cap from dugite's existing per-BLOCK
    // 1 MiB `BodyRefScriptsSizeTooBig` check (`eras/conway.rs`, Conway
    // BBODY rule, which sums ref-script size across every tx in a block) —
    // a single oversized-ref-script transaction well under the block-wide
    // limit was previously accepted at Phase-1 where cardano-node rejects
    // it outright.
    // ------------------------------------------------------------------
    // #1061: SKIPPED ENTIRELY when the tx declares `is_valid: false`.
    //
    // Haskell's `conwayLedgerTransition` runs this test only inside the
    // Phase2Valid branch (`eras/conway/impl/src/Cardano/Ledger/Conway/Rules/
    // Ledger.hs`):
    //
    //     if tx ^. isPhase2ValidTxL == Phase2Valid
    //       then do
    //         runTest $ validateTreasuryValue txBody (chainAccountState ^. casTreasuryL)
    //         runTest $ validateRefScriptSize pp (utxoState ^. utxoL) tx
    //
    // so a phase-2-failing tx is never checked for either. dugite ran both
    // unconditionally, which is a FALSE REJECT: cardano-node accepts such a tx
    // and dugite refuses it. At block level that means refusing a block
    // cardano-node accepts — the #985 symptom class, i.e. the dangerous
    // direction, not the safe one.
    //
    // The gate must SKIP the check, not suppress its failure: an is_valid=false
    // tx legitimately carries oversized reference scripts as far as the LEDGER
    // rule is concerned.
    //
    // Dijkstra checks both before it looks at the tag, and takes the limit from its parameters
    // (cardano-ledger 12.0.1 `Dijkstra/Rules/Ledger.hs:350-360, 429-430`).
    if super::dijkstra::treasury_and_ref_scripts_are_checked(tx, params) {
        let maximum = super::dijkstra::max_ref_script_size_per_tx(params);
        let total_ref_script_size = super::scripts::calculate_ref_script_size(
            &body.inputs,
            &body.reference_inputs,
            utxo_set,
        );
        if total_ref_script_size > maximum {
            errors.push(ValidationError::RefScriptsSizeTooBig {
                maximum,
                actual: total_ref_script_size,
            });
        }
    }

    // ------------------------------------------------------------------
    // A native script witness without its original bytes is refused, never hashed
    // over a re-encode, which may have the hash of another script. The decoders keep
    // the bytes, so no transaction from the wire ends here. Haskell has no such case:
    // its scripts are the bytes (`MemoBytes`).
    // ------------------------------------------------------------------
    if super::scripts::native_witness_bytes_missing(tx) {
        errors.push(ValidationError::MissingRawCbor);
    }

    // ------------------------------------------------------------------
    // Rule 9b: Witness completeness
    //
    // Not gated on earlier failures — see Rule 3's note. An input that is not in the
    // UTxO has no address and requires no witness (`getShelleyWitsVKeyNeededNoGov`,
    // cardano-ledger 8af7a3a915 `Shelley/UTxO.hs:217-227`: `Nothing -> ans`); what the
    // rest of the tx requires is still checked.
    // ------------------------------------------------------------------
    if !body.inputs.is_empty() {
        // The PROVIDED witness key-hash set: `keyHashWitnessesTxWits`, the
        // union of the vkey witnesses' and the bootstrap witnesses' key hashes
        // (see `provided_witness_key_hashes`). Every requirement below is
        // checked against this one set, as `validateNeededWitnesses` does.
        let vkey_witness_hashes: HashSet<Hash28> = provided_witness_key_hashes(tx);

        let available_script_hashes = collect_available_script_hashes(tx, utxo_set);

        // Check each input has a matching witness
        for input in &body.inputs {
            if let Some(utxo) = utxo_set.lookup(input) {
                #[allow(clippy::collapsible_match)]
                match utxo.address.payment_credential() {
                    Some(Credential::VerificationKey(keyhash)) => {
                        if !vkey_witness_hashes.contains(keyhash) {
                            errors.push(ValidationError::MissingInputWitness(keyhash.to_hex()));
                        }
                    }
                    Some(Credential::Script(script_hash)) => {
                        if !available_script_hashes.contains(script_hash) {
                            errors
                                .push(ValidationError::MissingScriptWitness(script_hash.to_hex()));
                        }
                    }
                    None => {
                        // Byron address — input coverage is enforced by
                        // check_byron_input_witnesses (every Byron input and
                        // Byron collateral input must be covered by a vkey OR
                        // bootstrap witness whose key hash equals the address
                        // root). No additional completeness check needed here.
                    }
                }
            }
        }

        // Check each COLLATERAL input has a matching vkey witness. Mirrors
        // Haskell `getConwayWitsVKeyNeeded` which unions the payment-key
        // hashes from `collateralInputs` into the required witness set
        // (alongside regular `inputs`). Collateral inputs are guaranteed
        // VKey-locked by the `ScriptsNotPaidUTxO` predicate in
        // `collateral::check_collateral`, so we only emit the vkey-witness
        // requirement — script collateral is already rejected upstream.
        //
        // Without this check, dugite admits a Plutus tx that supplies a
        // collateral input but omits the vkey witness for the collateral
        // payment key; cardano-node rejects the resulting block with
        // `ConwayUtxowFailure (MissingVKeyWitnessesUTXOW (NonEmptySet
        // (fromList [KeyHash <payment-key>])))`. Round-1 attempt 4
        // surfaced this on a cross-validate-cli `xv-03-plutus-spend-v3`
        // tx (block f8212b3d...@slot 508).
        for col_input in &body.collateral {
            if let Some(utxo) = utxo_set.lookup(col_input) {
                if let Some(Credential::VerificationKey(keyhash)) =
                    utxo.address.payment_credential()
                {
                    if !vkey_witness_hashes.contains(keyhash) {
                        errors.push(ValidationError::MissingInputWitness(keyhash.to_hex()));
                    }
                }
                // Script-locked collateral is rejected by check_collateral
                // (ScriptLockedCollateral); Byron/bootstrap collateral
                // (no payment credential) is handled by Rule 14
                // (`check_byron_input_witnesses`).
            }
        }

        // Check each withdrawal has a matching witness for its reward credential
        for reward_account_bytes in body.withdrawals.keys() {
            if let Some(cred) = extract_reward_credential(reward_account_bytes) {
                match cred {
                    Credential::VerificationKey(keyhash) => {
                        if !vkey_witness_hashes.contains(&keyhash) {
                            errors
                                .push(ValidationError::MissingWithdrawalWitness(keyhash.to_hex()));
                        }
                    }
                    Credential::Script(script_hash) => {
                        if !available_script_hashes.contains(&script_hash) {
                            errors.push(ValidationError::MissingWithdrawalScriptWitness(
                                script_hash.to_hex(),
                            ));
                        }
                    }
                }
            }
        }

        // Check each certificate has matching witnesses for required credentials.
        // Mirrors Haskell's conwayWitsVKeyNeeded which unions certificate witness
        // requirements with input/withdrawal witness requirements.
        for cert in &body.certificates {
            for required_keyhash in cert_required_witnesses(cert) {
                if !vkey_witness_hashes.contains(&required_keyhash) {
                    errors.push(ValidationError::MissingCertificateWitness(
                        required_keyhash.to_hex(),
                    ));
                }
            }
            // ...and the SCRIPT half. Inputs and withdrawals both had a
            // `Credential::Script` arm; certificates did not, so a certificate
            // whose subject is a script credential required nothing at all and
            // dugite accepted it unwitnessed. cardano-node 11.0.1 answers
            // `ConwayUtxowFailure (MissingScriptWitnessesUTXOW ...)`, verified
            // live on the devnet against a script-credential
            // `reg_deposit_cert`: dugite ACCEPTED, Haskell REJECTED.
            if let Some(required_script) = cert_required_script_witness(cert) {
                if !available_script_hashes.contains(&required_script) {
                    errors.push(ValidationError::MissingCertificateScriptWitness(
                        required_script.to_hex(),
                    ));
                }
            }
        }

        // Check each voting procedure has a matching witness for its voter
        // credential. Mirrors Haskell `conwayWitsVKeyNeeded` for Conway-era:
        // every voter in `votingProcedures` whose credential is a vkey hash
        // contributes a required witness. Script-credential voters are
        // already covered by the redeemer presence check in
        // `collateral::check_script_redeemers`.
        //
        // Reference: Haskell `Cardano.Ledger.Conway.Tx.witsVKeyNeeded` —
        // `getConwayWitsVKeyNeeded` unions input + withdrawal + cert + voter
        // + proposal witness requirements before checking against the
        // supplied witness set.
        //
        // Without this check, dugite admits a tx that has a voting
        // procedure with a vkey-credential voter (DRep KeyHashObj, CC hot
        // KeyHashObj) but no matching vkey witness; cardano-node rejects
        // the resulting block with `ConwayUtxowFailure
        // (MissingVKeyWitnessesUTXOW (NonEmptySet (fromList [...])))`.
        // Round-1 retry surfaced this with block fb4da1990e86...@slot 645.
        for voter in body.voting_procedures.keys() {
            let required_keyhash: Option<Hash28> = match voter {
                dugite_primitives::transaction::Voter::ConstitutionalCommittee(cred)
                | dugite_primitives::transaction::Voter::DRep(cred) => match cred {
                    Credential::VerificationKey(h) => Some(*h),
                    Credential::Script(_) => None, // script voter — covered by redeemer check
                },
                // StakePool voters are pool-cold-key hashes. dugite stores
                // them as Hash32 (28-byte hash padded — see memory note
                // "28-byte hash types must be padded to 32 bytes"). The
                // witness set uses Hash28, so unpad by taking the first 28
                // bytes. Pool cold keys are always 28-byte BLAKE2b-224.
                dugite_primitives::transaction::Voter::StakePool(pool_hash32) => {
                    let mut buf = [0u8; 28];
                    buf.copy_from_slice(&pool_hash32.0[..28]);
                    Some(dugite_primitives::hash::Hash::<28>(buf))
                }
            };
            if let Some(kh) = required_keyhash {
                if !vkey_witness_hashes.contains(&kh) {
                    errors.push(ValidationError::MissingCertificateWitness(kh.to_hex()));
                }
            }
        }

        // The SCRIPT half of the Voting and Proposing purposes (#1288).
        // Haskell's `babbageMissingScripts` (`Babbage/Rules/Utxow.hs:200-208`,
        // reused by Conway) is `missing = (neededScriptHashes \ refScripts) \
        // witnessScripts` over EVERY needed script, and Conway's
        // `getConwayScriptsNeeded` (`Conway/UTxO.hs:62-98`, cardano-ledger
        // f649f9751074d2ab3de033fc3912f29c9862c1f5) adds `votingScriptsNeeded`
        // (a script-credential DRep or committee HOT voter; stake-pool voters
        // are never scripts) and `proposingScriptsNeeded` (the guardrail hash of
        // a `ParameterChange` / `TreasuryWithdrawals`). Inputs, withdrawals and
        // certificates were covered above; these two were not, so an unprovided
        // guardrail or script voter was accepted. All of them surface as the one
        // `MissingScriptWitnessesUTXOW` predicate on the wire.
        for voter in body.voting_procedures.keys() {
            if let dugite_primitives::transaction::Voter::ConstitutionalCommittee(
                Credential::Script(h),
            )
            | dugite_primitives::transaction::Voter::DRep(Credential::Script(h)) = voter
            {
                if !available_script_hashes.contains(h) {
                    errors.push(ValidationError::MissingScriptWitness(h.to_hex()));
                }
            }
        }
        for proposal in &body.proposal_procedures {
            if let Some(h) = super::collateral::govaction_policy_hash(&proposal.gov_action) {
                if !available_script_hashes.contains(h) {
                    errors.push(ValidationError::MissingScriptWitness(h.to_hex()));
                }
            }
        }

        // The SUB-TRANSACTIONS' needed scripts (#1286). Dijkstra's UTXOW checks
        // missing scripts ONCE, over every level (`dijkstraUtxowTransition`,
        // `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Rules/Utxow.hs:241-266`,
        // cardano-ledger a88b60bd, identical in f649f975 and 95b369053fd3 but for
        // the helper's name):
        //
        //   allScriptHashesNeeded = Set.unions $ topScriptHashesNeeded
        //       : (getScriptsHashesNeeded . scriptsNeededStAnnTx <$> subStAnnTxs)
        //   witnessScripts = Map.keysSet (tx ^. witsTxL . scriptTxWitsL)
        //       <> foldMap (Map.keysSet . (^. witsTxL . scriptTxWitsL)) subTxs
        //   allRefScriptInputs = <top ref inputs> <> <top inputs>
        //       <> foldMap (<sub ref inputs> <> <sub inputs>) subTxs
        //   refScripts = Map.keysSet $ getReferenceScripts originalUtxo allRefScriptInputs
        //   runTest $ Babbage.babbageMissingScripts pp allScriptHashesNeeded refScripts witnessScripts
        //
        // `dijkstraSubUtxowTransition` (`Rules/SubUtxow.hs:219-259`) has NO
        // missing-script test: the sub-transactions' needs are reported here, by
        // the top-level UTXOW, as `MissingScriptWitnessesUTXOW`, and any level's
        // script satisfies any level's need. The top-level needs are checked
        // per purpose above; this adds every hash only a sub-transaction needs.
        //
        // Provided here is everything Haskell's `refScripts ∪ witnessScripts`
        // holds, with a sub-transaction's witness NATIVE script hashed over its
        // original bytes (#1289). A sub-transaction's PLUTUS script satisfies the
        // need here as in Haskell; `apply_sub_transactions` then refuses the
        // sub-transaction, because dugite does not run sub-transaction Plutus.
        if tx.era >= Era::Dijkstra && !body.sub_transactions.is_empty() {
            let top_needed = script_hashes_needed(tx, utxo_set);
            let mut provided = available_script_hashes.clone();
            provided.extend(sub_txs_reference_script_hashes(tx, utxo_set));
            provided.extend(sub_txs_witness_script_hashes(tx));
            let mut missing: Vec<Hash28> = sub_txs_script_hashes_needed(tx, utxo_set)
                .into_iter()
                .filter(|h| !top_needed.contains(h) && !provided.contains(h))
                .collect();
            // Ascending: the order of Haskell's `Set ScriptHash`.
            missing.sort();
            for h in missing {
                errors.push(ValidationError::MissingScriptWitness(h.to_hex()));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 9c: Datum witness completeness
    //
    // Enforced only when all inputs resolve successfully (Rule 2 found no
    // missing UTxOs) to avoid confusing secondary errors.  We also skip
    // when there are already errors that would prevent meaningful datum
    // checks (e.g. Rule 2 failures leave UTxOs unresolvable).
    //
    // Two sub-checks mirror Haskell's Alonzo UTXOW rules:
    //   - missingRequiredDatums:          script-locked inputs with DatumHash
    //     but no matching witness datum → MissingDatumWitness
    //   - notAllowedSupplementalDatums:   witness datums not needed by any
    //     input or output → ExtraDatumWitness
    // ------------------------------------------------------------------
    if errors.is_empty() {
        let script_versions = super::collateral::plutus_script_version_map(tx, utxo_set);
        super::datum::check_datum_witnesses(tx, utxo_set, &script_versions, errors);
    }

    // ------------------------------------------------------------------
    // Rule 10: Required signers must have corresponding vkey witnesses
    // ------------------------------------------------------------------
    if !body.required_signers.is_empty() {
        // Haskell's `reqSignerHashes` are members of `needed`, checked against
        // the same provided set (`keyHashWitnessesTxWits`) as every other
        // requirement. D9 / audit #544: only well-formed 32-byte vkeys are
        // hashed, so a malformed vkey never satisfies a required signer.
        let provided = provided_witness_key_hashes(tx);
        for required_signer in &body.required_signers {
            // Compare first 28 bytes (Hash32 may be zero-padded Hash28)
            let signer_28 = &required_signer.as_bytes()[..28];
            let has_witness = provided.iter().any(|kh| kh.as_bytes() == signer_28);
            if !has_witness {
                errors.push(ValidationError::MissingRequiredSigner(
                    required_signer.to_hex(),
                ));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rule 13: Native script evaluation
    // ------------------------------------------------------------------
    // Haskell `ScriptWitnessNotValidatingUTXOW`. Every native script that is
    // PROVIDED and (from Babbage on) NEEDED is evaluated, and the hashes of
    // all that fail are reported together in one error. "Provided" includes
    // the reference scripts on spending and reference inputs, so a native
    // script supplied only by a reference input is evaluated exactly like a
    // witness-set one. See `failed_native_script_hashes` for the Haskell
    // source this mirrors.
    let failed_native = failed_native_script_hashes(tx, utxo_set);
    if !failed_native.is_empty() {
        errors.push(ValidationError::NativeScriptFailed {
            hashes: failed_native.iter().map(|h| h.to_hex()).collect(),
        });
    }

    // ------------------------------------------------------------------
    // Rule 14: Witness signature verification
    //
    // Haskell runs all UTXOW predicates independently — Rule 14 fires even
    // when other rules have also fired (e.g. missing-input). We mirror that
    // behaviour so operators receive the full error set on one submission.
    // `tx.hash` is always populated during deserialization.
    //
    // VKeyWitness: 32-byte Ed25519 key + 64-byte signature.
    // BootstrapWitness (Byron): 32-byte public_key + 32-byte chain_code; separate verifier:
    //   (a) verifies the signature using the 32-byte public_key directly, and
    //   (b) checks the address-binding (computed root vs Byron address root
    //       stored in the UTxO being spent).
    // ------------------------------------------------------------------
    {
        let tx_hash_bytes = tx.hash.as_bytes();

        errors.extend(verify_witness_signatures(
            &tx.witness_set.vkey_witnesses,
            tx_hash_bytes,
        ));
        errors.extend(verify_bootstrap_witnesses(
            tx,
            utxo_set,
            tx_hash_bytes,
            params.protocol_version_major,
        ));
    }
}

// ---------------------------------------------------------------------------
// Inline unit tests for Phase-1 validation rules
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dugite_primitives::address::{Address, EnterpriseAddress};
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::network::NetworkId;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::SlotNo;
    use dugite_primitives::transaction::{
        BootstrapWitness, ExUnits, OutputDatum, Redeemer, RedeemerTag, Transaction,
        TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet, VKeyWitness,
    };
    use dugite_primitives::value::{AssetName, Lovelace, Value};

    use crate::utxo::UtxoSet;
    use crate::validation::{
        validate_transaction, validate_transaction_with_pools, ValidationError,
    };

    // -----------------------------------------------------------------------
    // cert_required_script_witness — Haskell getScriptWitnessConwayTxCert parity
    //
    // dugite had NO script-witness requirement for certificates at all, so a
    // script-credential certificate could be submitted unwitnessed and dugite
    // accepted it while cardano-node 11.0.1 answered
    // MissingScriptWitnessesUTXOW. These pin the per-certificate rule, and in
    // particular the ONE case that is genuinely permissionless.
    // -----------------------------------------------------------------------

    fn script_cred() -> Credential {
        Credential::Script(Hash28::from_bytes([0xABu8; 28]))
    }
    fn key_cred() -> Credential {
        Credential::VerificationKey(Hash28::from_bytes([0xCDu8; 28]))
    }
    fn script_h() -> Hash28 {
        Hash28::from_bytes([0xABu8; 28])
    }

    #[test]
    fn reg_cert_index0_is_permissionless() {
        // The deposit-less Shelley form is the ONLY certificate that needs no
        // witness for a script credential — Haskell keeps it that way "only
        // during the transitional period of Conway era".
        use dugite_primitives::transaction::Certificate;
        let c = Certificate::StakeRegistration(script_cred());
        assert_eq!(super::cert_required_script_witness(&c), None);
    }

    #[test]
    fn reg_deposit_cert_index7_requires_script_witness() {
        // The trap: "registration" is NOT uniformly permissionless. The Conway
        // explicit-deposit form DOES require the script to authorise it. This
        // is the exact shape that dugite accepted and cardano-node rejected.
        use dugite_primitives::transaction::Certificate;
        let c = Certificate::ConwayStakeRegistration {
            credential: script_cred(),
            deposit: Lovelace(2_000_000),
        };
        assert_eq!(super::cert_required_script_witness(&c), Some(script_h()));
    }

    #[test]
    fn key_credential_certs_need_no_script_witness() {
        use dugite_primitives::transaction::Certificate;
        let c = Certificate::ConwayStakeRegistration {
            credential: key_cred(),
            deposit: Lovelace(2_000_000),
        };
        assert_eq!(super::cert_required_script_witness(&c), None);
    }

    #[test]
    fn pool_certs_are_never_script_witnessed() {
        // Haskell: "PoolIds can't be Scripts" — Nothing unconditionally.
        use dugite_primitives::transaction::Certificate;
        let c = Certificate::PoolRetirement {
            pool_hash: Hash28::from_bytes([0x11u8; 28]),
            epoch: 5,
        };
        assert_eq!(super::cert_required_script_witness(&c), None);
    }

    // -----------------------------------------------------------------------
    // Test fixture: a minimal valid Conway transaction
    //
    // UTxO:   1 input  → 10_000_000 lovelace
    // Output: 1 output →  9_800_000 lovelace
    // Fee:                  200_000 lovelace
    // -----------------------------------------------------------------------

    /// Build a UTxO set with one entry worth 10M lovelace, plus the corresponding
    /// [`TransactionInput`] that spends it.  The UTxO output uses a Byron address
    /// (a valid fixture address, see `crate::byron_fixture`) and the
    /// transaction carries the vkey witness that covers it (Rule 9b).
    fn make_valid_tx() -> (UtxoSet, Transaction, TransactionInput) {
        let mut utxo_set = UtxoSet::new();

        // A valid Byron address: Rule 9b demands the witness for its root.
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAAu8; 32]),
            index: 0,
        };
        let utxo_output = TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(input.clone(), utxo_output);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input.clone()],
                outputs: vec![TransactionOutput {
                    address: Address::Enterprise(dugite_primitives::address::EnterpriseAddress {
                        network: dugite_primitives::network::NetworkId::Mainnet,
                        payment: dugite_primitives::credentials::Credential::VerificationKey(
                            Hash28::from_bytes([0x22; 28]),
                        ),
                    }),
                    value: Value::lovelace(9_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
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
                direct_deposits: ::std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![crate::byron_fixture::witness(&Hash32::ZERO)],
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
        };

        (utxo_set, tx, input)
    }

    // -----------------------------------------------------------------------
    // Test 1 — baseline: valid transaction passes all Phase-1 rules
    // -----------------------------------------------------------------------
    #[test]
    fn test_valid_tx_passes() {
        let (utxo_set, tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok(), "expected Ok(()), got {result:?}");
    }

    // -----------------------------------------------------------------------
    // Test 2 — Rule 1: no inputs
    // -----------------------------------------------------------------------
    #[test]
    fn test_no_inputs() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.inputs.clear();
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::NoInputs)),
            "expected NoInputs, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 3 — Rule 2: input references a UTxO entry that does not exist
    // -----------------------------------------------------------------------
    #[test]
    fn test_all_inputs_must_exist() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Overwrite the tx_id so it no longer matches the UTxO.
        tx.body.inputs[0].transaction_id = Hash32::from_bytes([0xBBu8; 32]);
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))),
            "expected BadInputsUTxO, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 4 — Rule 3: ADA value not conserved (output + fee > input)
    // -----------------------------------------------------------------------
    #[test]
    fn test_value_not_conserved_ada() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Inflate the output so that output(10_000_000) + fee(200_000) > input(10_000_000).
        tx.body.outputs[0].value = Value::lovelace(10_000_000);
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "expected ValueNotConserved, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 5 — Rule 3b: multi-asset not conserved (minted tokens not in outputs)
    // -----------------------------------------------------------------------
    #[test]
    fn test_value_not_conserved_multiasset() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let policy = Hash28::from_bytes([0x11u8; 28]);
        let asset = AssetName::new(b"COIN".to_vec()).unwrap();
        // Mint 100 tokens but produce no multi-asset output.
        tx.body.mint.entry(policy).or_default().insert(asset, 100);
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "expected MultiAssetNotConserved, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 6 — Rule 3c: minting policy present but no matching script witness
    // -----------------------------------------------------------------------
    #[test]
    fn test_mint_without_policy_script() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let policy = Hash28::from_bytes([0x22u8; 28]);
        let asset = AssetName::new(b"TKN".to_vec()).unwrap();
        // Mint and output the same amount so Rule 3b passes, but no script
        // witness is provided so Rule 3c fires.
        tx.body
            .mint
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 50);
        // Mirror the minted tokens in the output so value is conserved.
        tx.body.outputs[0]
            .value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 50);
        let params = ProtocolParameters::mainnet_defaults();
        // The validation should fail with a script-related error.
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(
                |e| matches!(e, ValidationError::MissingScriptWitness(h) if *h == policy.to_hex())
            ),
            "expected the policy as a missing script, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 7 — Rule 4: declared fee is below the computed minimum fee
    // -----------------------------------------------------------------------
    #[test]
    fn test_fee_too_small() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Move almost all lovelace to the output, leaving only 1 lovelace as fee.
        tx.body.outputs[0].value = Value::lovelace(9_999_999);
        tx.body.fee = Lovelace(1);
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::FeeTooSmall { .. })),
            "expected FeeTooSmall, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 8 — Rule 5: output below minimum UTxO value
    // -----------------------------------------------------------------------
    #[test]
    fn test_output_below_min_utxo() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Keep value conservation: output(1) + fee(9_999_999) = input(10_000_000).
        tx.body.outputs[0].value = Value::lovelace(1);
        tx.body.fee = Lovelace(9_999_999);
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::OutputTooSmall { .. })),
            "expected OutputTooSmall, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 9 — Rule 5a: output value CBOR size exceeds max_val_size
    // -----------------------------------------------------------------------
    #[test]
    fn test_output_value_too_large() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Build a multi-asset output with many policies so the estimated CBOR
        // size of the value map exceeds max_val_size (5000 bytes in mainnet
        // defaults).  Each policy+1 asset adds roughly 37 bytes; 140 policies
        // ≈ 5180 bytes which is safely above the 5000 byte limit.
        let mut multi_asset_value = Value::lovelace(9_800_000);
        for i in 0u8..140 {
            let mut policy_bytes = [0u8; 28];
            policy_bytes[0] = i;
            policy_bytes[1] = 0xFF;
            let policy = Hash28::from_bytes(policy_bytes);
            let asset = AssetName::new(vec![i; 4]).unwrap();
            multi_asset_value
                .multi_asset
                .entry(policy)
                .or_default()
                .insert(asset, 1);
        }
        tx.body.outputs[0].value = multi_asset_value;
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::OutputValueTooLarge { .. })),
            "expected OutputValueTooLarge, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 9b — Rule 5a (issue #930): real preprod Conway tx 96ae78f7 whose
    // output[1] value measures EXACTLY maxValSize=5000 under Haskell's
    // `encodeMap` semantics (definite-length map header for <= 23 entries,
    // indefinite 0xbf...0xff above) but 5001 under a definite-only encoder
    // (its 324-entry inner asset map costs a 3-byte definite header vs the
    // fixed 2-byte indefinite overhead).
    //
    // tx 96ae78f724a27b0d76c3d6a861857af3a644de971fe0c7fcbefe4e45811e5687
    // preprod epoch 303, slot 129586448, block 4990228 (PV10 Conway).
    // output[1]: coin=3804474262, 6 policies, 358 assets total, one inner
    // map of 324 entries. Every Haskell node accepted it; dugite v2.4.0
    // rejected it with OutputValueTooLarge { maximum: 5000, actual: 5001 }.
    //
    // Like test 31c this validates against an empty UTxO (BadInputs et al.
    // are expected); the invariant is solely about OutputValueTooLarge.
    // -----------------------------------------------------------------------
    const TX_96AE78F7_HEX: &str = include_str!("fixtures/tx-96ae78f7.hex");

    #[test]
    fn test_preprod_conway_maxvalsize_exact_bound_96ae78f7() {
        let s = TX_96AE78F7_HEX.trim();
        let bytes: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect();
        // Decode as era 6 (Conway).
        let tx = dugite_serialization::decode::decode_transaction(6, &bytes)
            .expect("decode real preprod Conway tx 96ae78f7");

        // Pin the on-chain shape that produces the divergence.
        assert_eq!(tx.body.outputs.len(), 3, "tx has 3 outputs");
        let value = &tx.body.outputs[1].value;
        assert_eq!(value.multi_asset.len(), 6, "output[1] has 6 policies");
        let total_assets: usize = value.multi_asset.values().map(|a| a.len()).sum();
        assert_eq!(total_assets, 358, "output[1] has 358 assets");
        let over_23: Vec<usize> = value
            .multi_asset
            .values()
            .map(|a| a.len())
            .filter(|n| *n > 23)
            .collect();
        assert_eq!(
            over_23,
            vec![324],
            "exactly one inner asset map above the encodeMap threshold"
        );

        // The Rule-5a measurement must match Haskell's serialize length.
        assert_eq!(
            crate::validation::scripts::estimate_value_cbor_size(value),
            5000,
            "output[1] value must measure 5000 bytes (Haskell encodeMap), not 5001"
        );

        // Full Phase-1 at maxValSize=5000 (mainnet/preprod default) must NOT
        // report OutputValueTooLarge — the tx sits exactly at the strict
        // `>` bound and is legal.
        let empty_utxo = UtxoSet::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10; // preprod Conway PV10
        assert_eq!(params.max_val_size, 5000);
        let result = validate_transaction(
            &tx,
            &empty_utxo,
            &params,
            129_586_448,
            bytes.len() as u64,
            None,
        );
        let has_too_large = match &result {
            Ok(()) => false,
            Err(errors) => errors
                .iter()
                .any(|e| matches!(e, ValidationError::OutputValueTooLarge { .. })),
        };
        assert!(
            !has_too_large,
            "OutputValueTooLarge must not fire at maxValSize=5000 (issue #930): {result:?}"
        );

        // And at maxValSize=4999 the same output MUST be rejected, with the
        // corrected actual=5000 measurement.
        params.max_val_size = 4999;
        let errors = validate_transaction(
            &tx,
            &empty_utxo,
            &params,
            129_586_448,
            bytes.len() as u64,
            None,
        )
        .expect_err("empty UTxO + maxValSize=4999 must fail");
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::OutputValueTooLarge {
                    maximum: 4999,
                    actual: 5000,
                    ..
                }
            )),
            "expected OutputValueTooLarge {{ maximum: 4999, actual: 5000 }}, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 10 — Rule 5c: output address on wrong network (testnet addr, mainnet node)
    // -----------------------------------------------------------------------
    #[test]
    fn test_network_id_mismatch() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Replace the output address with a testnet enterprise address.
        tx.body.outputs[0].address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0x33u8; 28])),
        });
        let params = ProtocolParameters::mainnet_defaults();
        // Validate with node_network = Mainnet so Rule 5c fires.
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(NetworkId::Mainnet),
            None,
            None,
            None,
            None, // constitution_script_hash
            None, // vote_delegations
        )
        .unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::WrongNetworkInOutput { .. })),
            "expected WrongNetworkInOutput, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 11 — Rule 6: transaction size exceeds max_tx_size
    // -----------------------------------------------------------------------
    #[test]
    fn test_tx_size_too_large() {
        let (utxo_set, tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // Pass a size that exceeds max_tx_size (16384 in mainnet defaults).
        let too_large = params.max_tx_size + 1;
        let errors =
            validate_transaction(&tx, &utxo_set, &params, 100, too_large, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::TxTooLarge { .. })),
            "expected TxTooLarge, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 12 — Rule 7: TTL expired
    // -----------------------------------------------------------------------
    #[test]
    fn test_ttl_expired() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.ttl = Some(SlotNo(50));
        let params = ProtocolParameters::mainnet_defaults();
        // current_slot(100) > ttl(50) → TtlExpired
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::TtlExpired { .. })),
            "expected TtlExpired, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 13 — Rule 8: validity interval start not yet reached
    // -----------------------------------------------------------------------
    #[test]
    fn test_validity_interval_not_started() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.validity_interval_start = Some(SlotNo(200));
        let params = ProtocolParameters::mainnet_defaults();
        // current_slot(100) < validity_start(200) → NotYetValid
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::NotYetValid { .. })),
            "expected NotYetValid, got {errors:?}"
        );
    }

    /// Bootstrap binding runs in the HASKELL direction: a redundant bootstrap
    /// witness alongside all-Shelley inputs is LEGAL (legacy Daedalus wallets
    /// attach both vkey + bootstrap witnesses for the same key). Two confirmed
    /// mainnet txs (blocks 9,074,761 / 9,075,213) were falsely rejected by the
    /// previous wrong-direction check. Uses the on-chain witness key material.
    #[test]
    fn test_redundant_bootstrap_witness_on_shelley_inputs_accepted() {
        let (utxo_set, mut tx, _input) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();

        // On-chain witness from mainnet tx 432b916e…: vkey b7a8e15f…,
        // chain_code all-zeros, attributes = {} (0xA0). Signature is not the
        // subject here (signature validity is checked by a different rule);
        // assert specifically that NO binding/missing-input-witness error
        // fires for the redundant bootstrap witness.
        let mut vkey = vec![0u8; 32];
        vkey[0] = 0xb7;
        vkey[1] = 0xa8;
        vkey[2] = 0xe1;
        vkey[3] = 0x5f;
        tx.witness_set
            .bootstrap_witnesses
            .push(dugite_primitives::transaction::BootstrapWitness {
                vkey,
                signature: vec![0u8; 64],
                chain_code: vec![0u8; 32],
                attributes: vec![0xA0],
            });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let binding_or_missing = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::MissingInputWitness(_))
                || matches!(e, ValidationError::InvalidWitnessSignature(s2) if s2.contains("binding"))
        }));
        assert!(
            !binding_or_missing,
            "a redundant bootstrap witness with all-Shelley inputs must not fire \
             a binding/missing-witness error (Haskell alonzoStyleWitness has no \
             witness→input predicate); got {result:?}"
        );
    }

    /// Rule 6 must use the Haskell size (`toCBORForSizeComputation` =
    /// wire − 1 for Alonzo+): a tx whose FULL wire size is max_tx_size + 1
    /// is exactly at the Haskell limit and must be ACCEPTED (proven on-chain
    /// at mainnet slot 94,062,660); one more byte must be rejected.
    #[test]
    fn test_max_tx_size_uses_haskell_size_for_alonzo_plus() {
        let (utxo_set, mut tx, _input) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        let max = params.max_tx_size;

        // Alonzo+ wire form: raw_cbor starting 0x84 → fee/size measure = wire − 1.
        let mut wire = vec![0x84u8];
        wire.resize((max + 1) as usize, 0);
        tx.raw_cbor = Some(wire.clone());
        let result = validate_transaction(&tx, &utxo_set, &params, 100, max + 1, None);
        let too_large = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::TxTooLarge { .. })
        }));
        assert!(
            !too_large,
            "wire size max+1 (Haskell size == max) must NOT be TxTooLarge; got {result:?}"
        );

        let mut wire2 = vec![0x84u8];
        wire2.resize((max + 2) as usize, 0);
        tx.raw_cbor = Some(wire2);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, max + 2, None);
        let too_large = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::TxTooLarge { .. })
        }));
        assert!(
            too_large,
            "wire size max+2 (Haskell size == max+1) must be TxTooLarge; got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 14 — Rule 9 (PV gating, dugite #470):
    //   PV <= 10 → phase-1 rejects with `ReferenceInputOverlapsInput`
    //              (`BabbageNonDisjointRefInputs`).
    //   PV >= 11 → phase-1 accepts the overlap (Haskell cardano-ledger
    //              PR #5011 relaxed the rule for V1/V2/native; the equivalent
    //              check moved into PlutusV3 TxInfo translation as a phase-2
    //              `BadTranslation`).
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_inputs_must_be_disjoint() {
        // PV 10 (pre-relaxation): overlap must be rejected at phase-1.
        let (utxo_set, mut tx, input) = make_valid_tx();
        tx.body.reference_inputs.push(input.clone());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ReferenceInputOverlapsInput(_))),
            "PV 10: expected ReferenceInputOverlapsInput, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 14-pre — Babbage PV7/PV8: overlap must be ACCEPTED.
    //
    // Haskell `disjointRefInputs` (Babbage Rules/Utxo.hs, post-#5011) fires
    // only when `pvMajor > eraProtVerHigh @BabbageEra (= 8) && pvMajor < 11`,
    // i.e. PV9/PV10 only. Within Babbage itself (PV7/PV8) the rule does NOT
    // exist — mainnet ep387 carries such txs (17 observed live on 2026-06-12
    // as false ReferenceInputOverlapsInput divergences on confirmed blocks
    // before this lower bound was added).
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_inputs_overlap_accepted_at_babbage_pv7_pv8() {
        for pv in [7u64, 8] {
            let (utxo_set, mut tx, input) = make_valid_tx();
            tx.body.reference_inputs.push(input.clone());
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
            assert!(
                result.is_ok(),
                "PV {pv} (Babbage) tx with input/refInput overlap must be accepted \
                 (Haskell disjointRefInputs fires only for 8 < pv < 11), got: {:?}",
                result.err()
            );
        }
    }

    /// PV9 (lower edge of the Conway enforcement window) must still reject —
    /// the rule window is exactly 8 < pv < 11.
    #[test]
    fn test_ref_inputs_overlap_rejected_at_pv9() {
        let (utxo_set, mut tx, input) = make_valid_tx();
        tx.body.reference_inputs.push(input.clone());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ReferenceInputOverlapsInput(_))),
            "PV 9: expected ReferenceInputOverlapsInput, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 14a — PV 11 with native-only tx and overlap: ACCEPT (no V3 → no
    // phase-2 BadTranslation either).
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_inputs_overlap_accepted_at_pv11_native() {
        let (utxo_set, mut tx, input) = make_valid_tx();
        tx.body.reference_inputs.push(input.clone());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "PV 11 native tx with overlap should be accepted, got errors: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test 14b — PV 11 with no overlap: ACCEPT.
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_inputs_no_overlap_at_pv11_accepted() {
        // Construct a tx with a reference input that *does* exist in the UTxO
        // set but is not in `body.inputs` — no overlap.
        let (mut utxo_set, mut tx, _) = make_valid_tx();
        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x77u8; 32]),
            index: 0,
        };
        let ref_output = TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(5_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(ref_input.clone(), ref_output);
        tx.body.reference_inputs.push(ref_input);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "PV 11 tx with non-overlapping ref input should be accepted, got: {:?}",
            result.err()
        );
    }

    // -----------------------------------------------------------------------
    // Test 14c — PV 11 with reference input NOT in UTxO: still
    // `BadInputsUTxO` (this rule is stable across all PVs).
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_inputs_not_found_at_pv11() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.reference_inputs.push(TransactionInput {
            transaction_id: Hash32::from_bytes([0xDEu8; 32]),
            index: 0,
        });
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))),
            "PV 11: expected BadInputsUTxO, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test — Rule 9c: per-transaction reference-script size cap
    //        (Haskell `ConwayTxRefScriptsSizeTooBig`)
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_script_size_over_per_tx_cap_rejected() {
        let (mut utxo_set, mut tx, input) = make_valid_tx();
        // Attach an oversized PlutusV3 reference script (204_801 bytes, one
        // over the 200 KiB = 204_800 byte cap) to the spent input's own UTxO.
        let big_script = vec![0u8; 204_801];
        let mut utxo_output = utxo_set.lookup(&input).unwrap().clone();
        utxo_output.script_ref = Some(dugite_primitives::transaction::ScriptRef::PlutusV3(
            big_script,
        ));
        utxo_set.insert(input.clone(), utxo_output);
        tx.body.fee = Lovelace(0); // avoid coupling to the fee formula
        tx.body.outputs[0].value = Value::lovelace(10_000_000);

        let params = ProtocolParameters::mainnet_defaults(); // PV 9
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::RefScriptsSizeTooBig {
                    maximum: 204_800,
                    actual: 204_801
                }
            )),
            "expected RefScriptsSizeTooBig{{maximum:204800,actual:204801}}, got {errors:?}"
        );
    }

    #[test]
    fn test_ref_script_size_at_per_tx_cap_accepted() {
        let (mut utxo_set, mut tx, input) = make_valid_tx();
        // Exactly at the cap (204_800 bytes) must NOT trigger the check
        // (Haskell: `totalRefScriptSize <= maxRefScriptSizePerTx`).
        let exact_script = vec![0u8; 204_800];
        let mut utxo_output = utxo_set.lookup(&input).unwrap().clone();
        utxo_output.script_ref = Some(dugite_primitives::transaction::ScriptRef::PlutusV3(
            exact_script,
        ));
        utxo_set.insert(input.clone(), utxo_output);
        tx.body.fee = Lovelace(0);
        tx.body.outputs[0].value = Value::lovelace(10_000_000);

        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::RefScriptsSizeTooBig { .. })),
            "exactly-at-cap ref script size must NOT trigger RefScriptsSizeTooBig, got {errors:?}"
        );
    }

    /// Per-tx limit boundary with an overlapping TxIn (legal from PV11): the
    /// spent input's own script is also listed as a reference input. The union
    /// by TxIn counts it once, so exactly 204,800 bytes is at the cap and
    /// 204,801 is one over, with `actual` reporting the once-counted size.
    #[test]
    fn test_ref_script_size_per_tx_cap_with_overlapping_txin() {
        for (len, over) in [(204_800usize, false), (204_801, true)] {
            let (mut utxo_set, mut tx, input) = make_valid_tx();
            let mut utxo_output = utxo_set.lookup(&input).unwrap().clone();
            utxo_output.script_ref =
                Some(dugite_primitives::transaction::ScriptRef::PlutusV3(vec![
                    0u8;
                    len
                ]));
            utxo_set.insert(input.clone(), utxo_output);
            tx.body.reference_inputs = vec![input.clone()];
            tx.body.fee = Lovelace(0);
            tx.body.outputs[0].value = Value::lovelace(10_000_000);

            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = 11;
            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .err()
                .unwrap_or_default();
            let hit = errors.iter().find_map(|e| match e {
                ValidationError::RefScriptsSizeTooBig { maximum, actual } => {
                    Some((*maximum, *actual))
                }
                _ => None,
            });
            if over {
                assert_eq!(
                    hit,
                    Some((204_800, 204_801)),
                    "overlapped 204,801-byte script is counted once and is one over, got {errors:?}"
                );
            } else {
                assert_eq!(
                    hit, None,
                    "overlapped 204,800-byte script is exactly at the cap, got {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_ref_script_size_skipped_pre_conway() {
        // The cap is a Conway-era constant (`ppMaxRefScriptSizePerTxG`) — it
        // does not exist pre-Conway, so must not fire at PV < 9.
        let (mut utxo_set, mut tx, input) = make_valid_tx();
        let big_script = vec![0u8; 204_801];
        let mut utxo_output = utxo_set.lookup(&input).unwrap().clone();
        utxo_output.script_ref = Some(dugite_primitives::transaction::ScriptRef::PlutusV1(
            big_script,
        ));
        utxo_set.insert(input.clone(), utxo_output);
        tx.body.fee = Lovelace(0);
        tx.body.outputs[0].value = Value::lovelace(10_000_000);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let errors = result.err().unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::RefScriptsSizeTooBig { .. })),
            "pre-Conway (PV8) must never fire RefScriptsSizeTooBig, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test — Rule 11: max collateral inputs, checked UNCONDITIONALLY
    //        (Haskell `TooManyCollateralInputs`, not gated on Plutus content)
    // -----------------------------------------------------------------------
    #[test]
    fn test_too_many_collateral_inputs_on_non_plutus_tx_rejected() {
        // A transaction with NO Plutus scripts and NO redeemers, but a
        // `collateral` field declaring more inputs than `max_collateral_inputs`.
        // Haskell's `TooManyCollateralInputs` is checked unconditionally
        // (`Babbage/Utxo.hs:412`), not gated on `redeemers` being non-empty —
        // before this fix dugite's `check_collateral` (and hence this
        // predicate) only ran when `has_plutus_scripts(tx)` was true, so this
        // tx was silently ACCEPTED.
        let (mut utxo_set, mut tx, _) = make_valid_tx();
        let mut collateral = Vec::new();
        for i in 0u8..4 {
            let col_input = TransactionInput {
                transaction_id: Hash32::from_bytes([0xF0 + i; 32]),
                index: 0,
            };
            utxo_set.insert(
                col_input.clone(),
                TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(5_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                },
            );
            collateral.push(col_input);
        }
        tx.body.collateral = collateral;

        let mut params = ProtocolParameters::mainnet_defaults();
        params.max_collateral_inputs = 3;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::TooManyCollateralInputs { max: 3, actual: 4 }
            )),
            "a non-Plutus tx with too many collateral inputs must be rejected, got {errors:?}"
        );
    }

    #[test]
    fn test_collateral_field_ignored_when_within_limit_on_non_plutus_tx() {
        let (mut utxo_set, mut tx, _) = make_valid_tx();
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xF9u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.body.collateral = vec![col_input];

        let params = ProtocolParameters::mainnet_defaults(); // max_collateral_inputs default is well above 1
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let errors = result.err().unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::TooManyCollateralInputs { .. })),
            "a single collateral input within the limit must not trigger TooManyCollateralInputs, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 15 — Rule 9: reference input does not exist in the UTxO set
    // -----------------------------------------------------------------------
    #[test]
    fn test_ref_inputs_must_exist() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Add a reference input that has no UTxO entry.
        tx.body.reference_inputs.push(TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        });
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))),
            "expected BadInputsUTxO, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 16 — Rule 10: required signer has no matching vkey witness
    // -----------------------------------------------------------------------
    #[test]
    fn test_required_signer_missing() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Declare a required signer whose hash is not present in the witness set.
        tx.body
            .required_signers
            .push(Hash32::from_bytes([0xDDu8; 32]));
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRequiredSigner(_))),
            "expected MissingRequiredSigner, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 17 — Rule 1c: auxiliary data hash declared but no auxiliary data body
    // -----------------------------------------------------------------------
    #[test]
    fn test_auxiliary_data_hash_mismatch() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Declare a hash but provide no auxiliary data.
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xEEu8; 32]));
        tx.auxiliary_data = None;
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::AuxiliaryDataHashWithoutData)),
            "expected AuxiliaryDataHashWithoutData, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 18 — Conway LEDGER rule: declared treasury value must match ledger
    // -----------------------------------------------------------------------
    #[test]
    fn test_treasury_value_mismatch() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Declare 999 lovelace in the tx body, but ledger holds 1000.
        tx.body.treasury_value = Some(Lovelace(999));
        let params = ProtocolParameters::mainnet_defaults();
        // protocol_version_major = 9 in mainnet_defaults() so the check fires.
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            Some(1000), // current_treasury
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // constitution_script_hash
            None, // vote_delegations
        )
        .unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::TreasuryValueMismatch { .. })),
            "expected TreasuryValueMismatch, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 19 — Rule 12: script data hash missing when Plutus scripts/redeemers present
    // -----------------------------------------------------------------------
    #[test]
    fn test_script_integrity_hash_mismatch() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Add a dummy PlutusV2 script byte-string and a redeemer so the
        // `has_plutus_scripts` guard fires and `check_script_data_hash` runs.
        // With `script_data_hash = None`, `MissingScriptDataHash` is pushed.
        tx.witness_set.plutus_v2_scripts.push(vec![0x01u8; 10]);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: dugite_primitives::transaction::PlutusData::Integer(num_bigint::BigInt::from(
                0i64,
            )),
            ex_units: ExUnits { mem: 0, steps: 0 },
        });
        // Deliberately leave script_data_hash as None → MissingScriptDataHash
        tx.body.script_data_hash = None;
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingScriptDataHash
                    | ValidationError::ScriptDataHashMismatch { .. }
            )),
            "expected MissingScriptDataHash or ScriptDataHashMismatch, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 20 — Rule 14: Ed25519 witness with a corrupt signature is rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_ed25519_signature_verification() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Append a vkey witness whose signature bytes are all zeros — this will
        // fail Ed25519 verification (or key parsing) and trigger the error.
        // Using `[1u8; 32]` as the vkey matches the pattern already verified in
        // the existing test suite (validation/tests.rs test_witness_signature_verification).
        tx.witness_set.vkey_witnesses.push(VKeyWitness {
            vkey: vec![1u8; 32],
            signature: vec![0u8; 64],
        });
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(_)
                    | ValidationError::InvalidWitnessKey { .. }
            )),
            "expected InvalidWitnessSignature, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 20a..20i — Rule 14 wrong-length witness rejection (issue #537)
    //
    // Haskell cardano-node rejects any witness whose signature is not 64
    // bytes (and whose vkey is not 32 bytes) at CBOR decode time via
    // `decodeSignedDSIGN`/`failSizeCheck`. Pallas-based decode keeps these
    // as variable-length `Bytes`, so dugite enforces the invariant in
    // Phase-1 (`verify_single_witness`).
    //
    // Regression matrix: every wrong size — including the truncated-64→63
    // case from the 314pool bounty repro — must produce
    // `InvalidWitnessSignature` rather than being silently accepted.
    // -----------------------------------------------------------------------

    /// Helper: build a valid baseline tx with one user-supplied vkey witness
    /// and validate it under mainnet defaults, returning the error list.
    fn validate_with_vkey_witness(vkey: Vec<u8>, signature: Vec<u8>) -> Vec<ValidationError> {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set
            .vkey_witnesses
            .push(VKeyWitness { vkey, signature });
        let params = ProtocolParameters::mainnet_defaults();
        validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err()
    }

    /// Helper: same as above but for BootstrapWitness (Byron).
    fn validate_with_bootstrap_witness(vkey: Vec<u8>, signature: Vec<u8>) -> Vec<ValidationError> {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set.bootstrap_witnesses.push(BootstrapWitness {
            vkey,
            signature,
            chain_code: vec![0u8; 32],
            attributes: vec![],
        });
        let params = ProtocolParameters::mainnet_defaults();
        validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err()
    }

    fn assert_invalid_witness(errors: &[ValidationError]) {
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(_)
                    | ValidationError::InvalidWitnessKey { .. }
            )),
            "expected InvalidWitnessSignature, got {errors:?}"
        );
    }

    // Truncated 64→63-byte signature — the exact 314pool bounty repro.
    #[test]
    fn test_vkey_witness_truncated_signature_63_rejected() {
        let errors = validate_with_vkey_witness(vec![1u8; 32], vec![0u8; 63]);
        assert_invalid_witness(&errors);
    }

    // Oversized signature.
    #[test]
    fn test_vkey_witness_oversized_signature_65_rejected() {
        let errors = validate_with_vkey_witness(vec![1u8; 32], vec![0u8; 65]);
        assert_invalid_witness(&errors);
    }

    // Empty signature — degenerate edge case.
    #[test]
    fn test_vkey_witness_empty_signature_rejected() {
        let errors = validate_with_vkey_witness(vec![1u8; 32], vec![]);
        assert_invalid_witness(&errors);
    }

    // Short vkey.
    #[test]
    fn test_vkey_witness_short_vkey_31_rejected() {
        let errors = validate_with_vkey_witness(vec![1u8; 31], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    // Long vkey.
    #[test]
    fn test_vkey_witness_long_vkey_33_rejected() {
        let errors = validate_with_vkey_witness(vec![1u8; 33], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    // Empty vkey — degenerate edge case (also exercises the slice-bound
    // guard `vkey[..8.min(vkey.len())]` was originally added for).
    #[test]
    fn test_vkey_witness_empty_vkey_rejected() {
        let errors = validate_with_vkey_witness(vec![], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    // Both vkey and signature wrong size simultaneously.
    #[test]
    fn test_vkey_witness_both_wrong_size_rejected() {
        let errors = validate_with_vkey_witness(vec![1u8; 31], vec![0u8; 63]);
        assert_invalid_witness(&errors);
    }

    // BootstrapWitness (Byron) — truncated signature must also be rejected
    // since `decodeSignedDSIGN` enforces the same 64-byte invariant on
    // Byron bootstrap witnesses.
    #[test]
    fn test_bootstrap_witness_truncated_signature_rejected() {
        let errors = validate_with_bootstrap_witness(vec![1u8; 32], vec![0u8; 63]);
        assert_invalid_witness(&errors);
    }

    // BootstrapWitness with short vkey.
    #[test]
    fn test_bootstrap_witness_short_vkey_rejected() {
        let errors = validate_with_bootstrap_witness(vec![1u8; 31], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    // Property test: across the full malformed-size lattice, validation
    // must report `InvalidWitnessSignature`. Witnesses with size {32, 64}
    // are excluded — they are exercised by `test_ed25519_signature_verification`
    // (where the all-zero sig still fails crypto verification).
    #[test]
    fn test_vkey_witness_length_lattice_rejected() {
        for vkey_len in [0usize, 1, 16, 31, 33, 48, 64, 128] {
            for sig_len in [0usize, 1, 32, 63, 65, 96, 128] {
                if vkey_len == 32 && sig_len == 64 {
                    continue;
                }
                let errors = validate_with_vkey_witness(vec![1u8; vkey_len], vec![0u8; sig_len]);
                assert!(
                    errors.iter().any(|e| matches!(
                        e,
                        ValidationError::InvalidWitnessSignature(_)
                    )),
                    "vkey_len={vkey_len} sig_len={sig_len}: expected InvalidWitnessSignature, got {errors:?}"
                );
            }
        }
    }

    // Diagnostic-quality check: the rejection message must surface both
    // observed lengths so operators can diagnose corrupt submissions.
    #[test]
    fn test_vkey_witness_malformed_error_message_includes_sizes() {
        // D2 fix: expect_size checks vkey first, then sig, each returning a separate error.
        // With vkey=31 bytes: error mentions "31" and "32" (expected).
        let errors = validate_with_vkey_witness(vec![1u8; 31], vec![0u8; 63]);
        let msg = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::InvalidWitnessSignature(s) => Some(s.clone()),
                _ => None,
            })
            .expect("InvalidWitnessSignature not found");
        // The error must reference the actual size (31) and the expected size (32)
        assert!(
            msg.contains("31"),
            "message must include actual vkey size: {msg}"
        );
        assert!(
            msg.contains("32"),
            "message must include expected vkey size: {msg}"
        );
        // Also verify wrong-size sig is rejected when vkey is correct
        let errors2 = validate_with_vkey_witness(vec![0u8; 32], vec![0u8; 63]);
        let msg2 = errors2
            .iter()
            .find_map(|e| match e {
                ValidationError::InvalidWitnessSignature(s) => Some(s.clone()),
                _ => None,
            })
            .expect("InvalidWitnessSignature not found for wrong-size sig");
        assert!(
            msg2.contains("63"),
            "message must include actual sig size: {msg2}"
        );
        assert!(
            msg2.contains("64"),
            "message must include expected sig size: {msg2}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — `PoolMedataHashTooBig` predicate (Haskell, Alonzo+)
    //
    // The protocol version gate. The rule through the node's own paths is in
    // `dugite-node`'s `pool_metadata_hash_tests`.
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_medata_hash_too_big_rejected_post_alonzo() {
        // pv_major = 5 (Alonzo), 33-byte hash → predicate fires.
        let oversized = vec![0u8; 33];
        assert!(super::is_pool_metadata_hash_too_big(&oversized, (5, 0)));
    }

    #[test]
    fn test_pool_medata_hash_too_big_skipped_pre_alonzo() {
        // pv_major = 4 (Mary), 33-byte hash → predicate inactive.
        let oversized = vec![0u8; 33];
        assert!(!super::is_pool_metadata_hash_too_big(&oversized, (4, 0)));
    }

    #[test]
    fn test_pool_medata_hash_gate_compares_the_minor_version() {
        // `pv > ProtVer (natVersion @4) 0`.
        let oversized = vec![0u8; 33];
        assert!(!super::is_pool_metadata_hash_too_big(&oversized, (3, 9)));
        assert!(!super::is_pool_metadata_hash_too_big(&oversized, (4, 0)));
        assert!(super::is_pool_metadata_hash_too_big(&oversized, (4, 1)));
    }

    #[test]
    fn test_pool_medata_hash_at_32_bytes_accepted() {
        // pv_major = 5, exactly 32 bytes → passes.
        let exact = vec![0u8; 32];
        assert!(!super::is_pool_metadata_hash_too_big(&exact, (5, 0)));
    }

    // -----------------------------------------------------------------------
    // Tests — `OutputBootAddrAttrsTooBig` predicate (Haskell, Shelley+)
    //
    // Per Haskell `bootstrapAddressAttrsSize` the measure is the HD payload's
    // content length plus the unknown attributes' content lengths (no CBOR
    // framing, no network magic); it must be <= 64. Outputs over the cap are
    // aggregated by index into a single `OutputBootAddrAttrsTooBig` error.
    // -----------------------------------------------------------------------

    /// A VALID Byron address (correct CRC) whose attribute map is `entries`
    /// (`(key, byte-string value)`, keys strictly increasing).
    fn synth_byron_address_with(entries: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut attributes = Vec::new();
        let mut e = minicbor::Encoder::new(&mut attributes);
        e.map(entries.len() as u64).unwrap();
        for (k, v) in entries {
            e.u8(*k).unwrap();
            e.bytes(v).unwrap();
        }
        dugite_primitives::address::byron::ByronAddressPayload {
            addr_type: dugite_primitives::address::byron::ByronAddrType::PubKey,
            root: [0u8; 28],
            attributes,
        }
        .to_wire_bytes()
    }

    fn byron_output_from(address_bytes: Vec<u8>) -> TransactionOutput {
        TransactionOutput {
            address: dugite_primitives::address::Address::Byron(
                dugite_primitives::address::ByronAddress {
                    payload: address_bytes,
                },
            ),
            value: Value::lovelace(2_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// One opaque attribute (key 3, which the ledger does not interpret)
    /// holding `attr_payload_len` bytes: Haskell measures exactly that many.
    fn byron_output_with_attr_payload(attr_payload_len: usize) -> TransactionOutput {
        byron_output_from(synth_byron_address_with(&[(
            3,
            vec![0xAAu8; attr_payload_len],
        )]))
    }

    /// An HD payload (key 1) of `hd_len` content bytes; Haskell measures
    /// exactly `hd_len`, whatever the CBOR framing around it costs.
    fn byron_output_with_hd_payload(hd_len: usize) -> TransactionOutput {
        let mut v = Vec::new();
        minicbor::Encoder::new(&mut v)
            .bytes(&vec![0xAAu8; hd_len])
            .unwrap();
        byron_output_from(synth_byron_address_with(&[(1, v)]))
    }

    #[test]
    fn test_output_boot_addr_attrs_too_big_rejected() {
        // 65 unknown-attribute bytes > 64 -> fires.
        let outputs = vec![byron_output_with_attr_payload(65)];
        let bad = super::output_boot_addr_attrs_too_big_indices(&outputs);
        assert_eq!(bad, vec![0]);
    }

    #[test]
    fn test_output_boot_addr_attrs_at_64_bytes_accepted() {
        // Exactly 64 unknown-attribute bytes -> at the cap -> accepted. (The
        // serialized map is 68 bytes: the old measure refused this.)
        let outputs = vec![byron_output_with_attr_payload(64)];
        let bad = super::output_boot_addr_attrs_too_big_indices(&outputs);
        assert!(bad.is_empty(), "expected empty, got {bad:?}");
    }

    #[test]
    fn test_output_boot_addr_hd_payload_boundary() {
        // 60 HD bytes (the serialized map is 66, over the old cap) and the
        // 64-byte boundary pass; 65 fires.
        for ok in [60, 64] {
            let bad =
                super::output_boot_addr_attrs_too_big_indices(&[byron_output_with_hd_payload(ok)]);
            assert!(bad.is_empty(), "HD payload of {ok} bytes: got {bad:?}");
        }
        let bad =
            super::output_boot_addr_attrs_too_big_indices(&[byron_output_with_hd_payload(65)]);
        assert_eq!(bad, vec![0], "HD payload of 65 bytes");
    }

    #[test]
    fn test_output_boot_addr_attrs_size_sums_hd_and_unknown() {
        // 40 HD + 24 unknown = 64 passes; 40 + 25 = 65 fires. The network magic
        // (key 2) is never counted.
        let mut hd = Vec::new();
        minicbor::Encoder::new(&mut hd)
            .bytes(&[0xAAu8; 40])
            .unwrap();
        let build = |unknown: usize| {
            byron_output_from(synth_byron_address_with(&[
                (1, hd.clone()),
                (2, vec![0x02]),
                (3, vec![0xBBu8; unknown]),
            ]))
        };
        assert!(super::output_boot_addr_attrs_too_big_indices(&[build(24)]).is_empty());
        assert_eq!(
            super::output_boot_addr_attrs_too_big_indices(&[build(25)]),
            vec![0]
        );
    }

    #[test]
    fn test_output_shelley_addr_not_checked() {
        // A Shelley enterprise output is not a Byron address → predicate skips it.
        let shelley_out = TransactionOutput {
            address: dugite_primitives::address::Address::Enterprise(
                dugite_primitives::address::EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: dugite_primitives::credentials::Credential::VerificationKey(
                        Hash28::from_bytes([0u8; 28]),
                    ),
                },
            ),
            value: Value::lovelace(2_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let outputs = vec![shelley_out];
        let bad = super::output_boot_addr_attrs_too_big_indices(&outputs);
        assert!(bad.is_empty());
    }

    #[test]
    fn test_output_no_outputs_passes() {
        let outputs: Vec<TransactionOutput> = vec![];
        let bad = super::output_boot_addr_attrs_too_big_indices(&outputs);
        assert!(bad.is_empty());
    }

    #[test]
    fn test_output_boot_addr_attrs_too_big_aggregates_indices() {
        // One good Byron output, one bad → only index 1 reported.
        let outputs = vec![
            byron_output_with_attr_payload(10),
            byron_output_with_attr_payload(100),
        ];
        let bad = super::output_boot_addr_attrs_too_big_indices(&outputs);
        assert_eq!(bad, vec![1]);
    }

    #[test]
    fn test_output_boot_addr_attrs_too_big_integration_via_validate_tx() {
        // Drive the predicate through the full Phase-1 validator: build a
        // tx whose only output is a Byron address with a 100-byte attr
        // payload. The error list must contain `OutputBootAddrAttrsTooBig`
        // with the offending index (0).
        let (mut utxo_set, mut tx, _) = make_valid_tx();
        tx.body.outputs[0] = byron_output_with_attr_payload(100);
        let _ = &mut utxo_set;
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        let found = errors.iter().any(|e| matches!(
            e,
            ValidationError::OutputBootAddrAttrsTooBig { oversized_outputs } if oversized_outputs == &vec![0]
        ));
        assert!(
            found,
            "expected OutputBootAddrAttrsTooBig with [0], got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 31 — Rule 1b: duplicate inputs rejected at Conway PV9+
    //
    // Haskell `decodeSetEnforceNoDuplicates` (PV >= 9) hard-fails on duplicates.
    // Dugite mirrors this at Phase-1 time.  `mainnet_defaults()` has PV9.
    // -----------------------------------------------------------------------
    #[test]
    fn test_duplicate_inputs_rejected_at_conway_pv9() {
        let (utxo_set, mut tx, input) = make_valid_tx();
        // Add the same input a second time.
        tx.body.inputs.push(input.clone());
        let params = ProtocolParameters::mainnet_defaults(); // PV9
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DuplicateInput(_))),
            "expected DuplicateInput at PV9, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 31b — Rule 1b: duplicate inputs silently accepted at Babbage PV8
    //
    // Haskell `decodeSet` at PV < 9 routes through `Set.fromList` which
    // silently deduplicates.  `BabbageUtxoPredFailure` has no DuplicateInput
    // constructor.  Real mainnet tx 5ca83e21… (epoch 484, slot 123728795,
    // PV8) has body key 0 = array(3) with the same TxIn listed twice; it was
    // accepted by cardano-node 8.x and is on-chain.
    // -----------------------------------------------------------------------
    #[test]
    fn test_duplicate_inputs_accepted_at_babbage_pv8() {
        let (utxo_set, mut tx, input) = make_valid_tx();
        // Add the same input a second time — simulating the PV8 wire encoding.
        tx.body.inputs.push(input.clone());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage
                                           // With a duplicate input and PV8, Phase-1 must NOT emit DuplicateInput.
                                           // (Other errors may fire — the point is DuplicateInput is absent.)
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let no_dup_error = match &result {
            Ok(()) => true,
            Err(errors) => !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DuplicateInput(_))),
        };
        assert!(
            no_dup_error,
            "DuplicateInput must not fire at PV8 (Babbage), got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 31c — Rule 1b: real mainnet Babbage tx 5ca83e21 with duplicate
    //             spend input accepted (issue #759 regression pin)
    //
    // tx 5ca83e216eb4fce8e907ed3597bd290261136ae97fc4cd7fbd5eadf9bbedf09f
    // mainnet epoch 484, slot 123728795, block 10294413 (PV8 = Babbage).
    // Body key 0 = plain array(3): [ab2829f0…#1, ab2829f0…#1, 3bd13603…#0]
    // The same TxIn `ab2829f03f…#1` appears twice.  Haskell accepted it
    // (it is on-chain); dugite must not reject with DuplicateInput.
    //
    // Note: this test decodes the raw CBOR and checks that DuplicateInput is
    // absent; it does NOT reconstruct a full UTxO environment, so Phase-1
    // may emit BadInputs/ValueNotConserved.  The critical invariant is that
    // DuplicateInput is NEVER in the error list when PV < 9.
    // -----------------------------------------------------------------------
    const TX_5CA83E21_HEX: &str = include_str!("fixtures/tx-5ca83e21.hex");

    #[test]
    fn test_mainnet_babbage_duplicate_input_5ca83e21_no_false_positive() {
        let s = TX_5CA83E21_HEX.trim();
        let bytes: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect();
        // Decode as era 5 (Babbage)
        let tx = dugite_serialization::decode::decode_transaction(5, &bytes)
            .expect("decode real mainnet Babbage tx 5ca83e21");

        // Verify the wire-level duplicate is preserved by the decoder
        assert_eq!(
            tx.body.inputs.len(),
            3,
            "wire has array(3); decoder must preserve physical element count"
        );
        assert_eq!(
            tx.body.inputs[0], tx.body.inputs[1],
            "first two inputs must be identical (wire duplicate)"
        );

        // Validate against an empty UTxO (BadInputs expected, DuplicateInput forbidden)
        let empty_utxo = UtxoSet::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // PV8 = Babbage
        let result = validate_transaction(&tx, &empty_utxo, &params, 123_728_795, 500, None);
        let has_dup_error = match &result {
            Ok(()) => false,
            Err(errors) => errors
                .iter()
                .any(|e| matches!(e, ValidationError::DuplicateInput(_))),
        };
        assert!(
            !has_dup_error,
            "DuplicateInput must not fire for PV8 Babbage tx 5ca83e21 (issue #759): {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 31d — Rule 2/3b (issue #786): a duplicated spend input against a
    // POPULATED UTxO set must not double-count the input's value at PV < 9.
    //
    // Haskell decodes pre-PV9 TxIn lists via `Set.fromList` (silent dedup)
    // and sums each distinct TxIn once. dugite previously summed the raw
    // `Vec` — a physical duplicate was counted twice, producing a false
    // `ValueNotConserved` on a historically-valid tx. The existing Test
    // 31b/31c regression only used an EMPTY UTxO (all `InputNotFound`), so
    // it never exercised the double-count in the ADA conservation sum.
    // -----------------------------------------------------------------------
    #[test]
    fn test_duplicate_input_not_double_counted_at_pv8_with_populated_utxo() {
        let (utxo_set, mut tx, input) = make_valid_tx();
        // Physically duplicate the (already-existing, populated) input —
        // simulating the PV8 wire encoding (`fixtures/tx-5ca83e21.hex`
        // class). The UTxO is worth 10_000_000; output=9_800_000 +
        // fee=200_000 already balances against ONE occurrence.
        tx.body.inputs.push(input);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage — Haskell silently dedups

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "PV8 duplicate input against a populated UTxO must not double-count the \
             input's value (false ValueNotConserved); got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 31e — Rule 3b (issue #786): a duplicated spend input carrying a
    // multi-asset bundle must not double-count the asset quantity at
    // PV < 9 either — same `Set.fromList` dedup as Rule 2's ADA sum.
    // -----------------------------------------------------------------------
    #[test]
    fn test_duplicate_input_multi_asset_not_double_counted_at_pv8() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([0x77u8; 28]);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xBBu8; 32]),
            index: 0,
        };
        let mut input_value = Value::lovelace(10_000_000);
        input_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 100);

        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: input_value,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Output carries the SAME 100 tokens back — value/asset conserved
        // against exactly ONE occurrence of the input.
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 100);

        let (_, mut tx, _) = make_valid_tx();
        // Physically duplicate the input (twice) to simulate the PV8 wire
        // encoding; the UTxO/output above are value- and asset-balanced
        // against exactly ONE occurrence.
        tx.body.inputs = vec![input.clone(), input];
        tx.body.outputs = vec![TransactionOutput {
            address: crate::byron_fixture::address(),
            value: output_value,
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }];

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage — Haskell silently dedups

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "PV8 duplicate multi-asset input must not double-count the asset quantity \
             (false MultiAssetNotConserved); got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 32 — Rule 7: TTL exactly at current_slot fails (slot >= TTL = invalid)
    //
    // Haskell `inInterval` (Cardano.Ledger.Shelley.Rules.Utxo): the tx is
    // valid only when `slot < invalidHereafter`.  Equality is OUT of the
    // interval, so dugite must emit `TtlExpired` at `slot == invalidHereafter`.
    // -----------------------------------------------------------------------
    #[test]
    fn test_ttl_at_current_slot_fails() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.ttl = Some(SlotNo(100));
        let params = ProtocolParameters::mainnet_defaults();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result
                .as_ref()
                .err()
                .map(|es| es
                    .iter()
                    .any(|e| matches!(e, ValidationError::TtlExpired { .. })))
                .unwrap_or(false),
            "TTL == current_slot must produce TtlExpired (Haskell `slot < invalidHereafter`), got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Rule 7 is era-specific (cardano-ledger f649f975):
    //   Shelley (PV 2):    Shelley/Rules/Utxo.hs `validateTimeToLive`,
    //                      `ttl >= slot`  -> valid AT slot == ttl.
    //   Allegra+ (PV >= 3): Allegra/Scripts.hs `inInterval`,
    //                      `slot < invalidHereafter` -> invalid AT slot == ttl.
    // Driven through `validate_transaction_with_context`, the production
    // entry point shared by block apply, mempool admission and revalidation.
    // -----------------------------------------------------------------------

    fn ttl_verdict(pv_major: u64, ttl: u64, slot: u64) -> Result<(), Vec<ValidationError>> {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.ttl = Some(SlotNo(ttl));
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv_major;
        // Shelley predates the per-byte min-UTxO rule; keep the output above
        // the flat minimum and pay a large fee so only Rule 7 is in question.
        params.min_utxo_value = Lovelace(1_000_000);
        crate::validation::validate_transaction_with_context(
            &tx,
            &utxo_set,
            &params,
            slot,
            300,
            None,
            crate::validation::ValidationContext::new(),
        )
    }

    fn has_ttl_expired(r: &Result<(), Vec<ValidationError>>) -> bool {
        r.as_ref().err().is_some_and(|es| {
            es.iter()
                .any(|e| matches!(e, ValidationError::TtlExpired { .. }))
        })
    }

    #[test]
    fn test_shelley_pv2_ttl_equal_to_slot_is_valid() {
        let r = ttl_verdict(2, 100, 100);
        assert!(
            !has_ttl_expired(&r),
            "Shelley validateTimeToLive is `ttl >= slot`: valid at slot == ttl, got {r:?}"
        );
        assert!(r.is_ok(), "only Rule 7 differs from a valid tx, got {r:?}");
    }

    #[test]
    fn test_shelley_pv2_ttl_one_below_slot_is_expired() {
        let r = ttl_verdict(2, 99, 100);
        assert!(has_ttl_expired(&r), "slot > ttl must expire, got {r:?}");
    }

    #[test]
    fn test_shelley_pv2_ttl_above_slot_is_valid() {
        let r = ttl_verdict(2, 101, 100);
        assert!(!has_ttl_expired(&r), "got {r:?}");
    }

    #[test]
    fn test_allegra_pv3_ttl_equal_to_slot_is_expired() {
        let r = ttl_verdict(3, 100, 100);
        assert!(
            has_ttl_expired(&r),
            "Allegra inInterval is `slot < invalidHereafter`: expired at slot == ttl, got {r:?}"
        );
    }

    #[test]
    fn test_allegra_pv3_ttl_one_above_slot_is_valid() {
        let r = ttl_verdict(3, 101, 100);
        assert!(!has_ttl_expired(&r), "got {r:?}");
    }

    /// Every post-Shelley protocol version keeps the exclusive upper bound.
    #[test]
    fn test_post_shelley_pvs_all_exclusive_upper_bound() {
        for pv in [3u64, 4, 5, 6, 7, 8, 9, 10, 11] {
            assert!(
                has_ttl_expired(&ttl_verdict(pv, 100, 100)),
                "PV{pv}: slot == invalidHereafter must be expired"
            );
            assert!(
                !has_ttl_expired(&ttl_verdict(pv, 101, 100)),
                "PV{pv}: slot < invalidHereafter must be valid"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Test 33 — Rule 8: validity start == current_slot passes (>= check)
    // -----------------------------------------------------------------------
    #[test]
    fn test_validity_interval_start_at_current_slot_passes() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.validity_interval_start = Some(SlotNo(100));
        let params = ProtocolParameters::mainnet_defaults();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let no_not_yet_valid = result.is_ok()
            || result
                .as_ref()
                .err()
                .map(|es| {
                    !es.iter()
                        .any(|e| matches!(e, ValidationError::NotYetValid { .. }))
                })
                .unwrap_or(true);
        assert!(
            no_not_yet_valid,
            "validity_interval_start == current_slot must NOT produce NotYetValid, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 34 — Rule 6: tx exactly at max_tx_size passes
    // -----------------------------------------------------------------------
    #[test]
    fn test_tx_exactly_at_max_size_passes() {
        let (utxo_set, tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // Pass tx_size == max_tx_size; should not produce TxTooLarge.
        let result = validate_transaction(&tx, &utxo_set, &params, 100, params.max_tx_size, None);
        let no_size_error = result.is_ok()
            || result
                .as_ref()
                .err()
                .map(|es| {
                    !es.iter()
                        .any(|e| matches!(e, ValidationError::TxTooLarge { .. }))
                })
                .unwrap_or(true);
        assert!(
            no_size_error,
            "tx_size == max_tx_size must NOT produce TxTooLarge"
        );
    }

    // -----------------------------------------------------------------------
    // Test 35 — Rule 6: tx one byte over max_tx_size rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_tx_one_over_max_size_rejected() {
        let (utxo_set, tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        let errors =
            validate_transaction(&tx, &utxo_set, &params, 100, params.max_tx_size + 1, None)
                .unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::TxTooLarge { .. })),
            "tx_size == max_tx_size + 1 must produce TxTooLarge, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 36 — Rule 4: fee exactly at minimum passes
    // -----------------------------------------------------------------------
    #[test]
    fn test_fee_exactly_at_minimum_passes() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // Set fee to the minimum fee for tx_size=300, then adjust output to balance.
        // min_fee = min_fee_a * tx_size + min_fee_b = 44*300 + 155381 = 168581 lovelace
        let min_fee = params.min_fee_a * 300 + params.min_fee_b;
        // Adjust output to conserve value: 10_000_000 - min_fee
        tx.body.fee = Lovelace(min_fee);
        tx.body.outputs[0].value = Value::lovelace(10_000_000 - min_fee);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let no_fee_error = result.is_ok()
            || result
                .as_ref()
                .err()
                .map(|es| {
                    !es.iter()
                        .any(|e| matches!(e, ValidationError::FeeTooSmall { .. }))
                })
                .unwrap_or(true);
        assert!(
            no_fee_error,
            "fee == min_fee must NOT produce FeeTooSmall, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 37 — Rule 4: fee one lovelace below minimum rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_fee_one_below_minimum_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        let min_fee = params.min_fee_a * 300 + params.min_fee_b;
        // Set fee just below minimum; add the lovelace to the output to stay balanced.
        if min_fee > 0 {
            tx.body.fee = Lovelace(min_fee - 1);
            tx.body.outputs[0].value = Value::lovelace(10_000_000 - (min_fee - 1));
        }
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::FeeTooSmall { .. })),
            "fee == min_fee - 1 must produce FeeTooSmall, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 38 — Rule 1e: pool retirement beyond e_max rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_retirement_beyond_e_max_rejected() {
        use dugite_primitives::transaction::Certificate;
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // e_max is typically 18 on mainnet.  Retirement at current_epoch + e_max + 1.
        let current_epoch: u64 = 500;
        let too_late_epoch = current_epoch + params.e_max + 1;
        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: Hash28::from_bytes([0x11u8; 28]),
            epoch: too_late_epoch,
        });
        // validate_transaction_with_pools signature:
        // (tx, utxo, params, current_slot, tx_size, slot_config,
        //  registered_pools, current_treasury, reward_accounts, current_epoch,
        //  registered_dreps, registered_vrf_keys, node_network,
        //  committee_members, committee_resigned, stake_key_deposits,
        //  constitution_script_hash, vote_delegations)
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            Some(current_epoch),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolRetirementTooLate { .. })),
            "retirement beyond e_max must produce PoolRetirementTooLate, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 39 — Rule 1e: pool retirement exactly at e_max passes
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_retirement_exactly_at_e_max_passes() {
        use dugite_primitives::transaction::Certificate;
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        let current_epoch: u64 = 500;
        let valid_epoch = current_epoch + params.e_max;
        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: Hash28::from_bytes([0x22u8; 28]),
            epoch: valid_epoch,
        });
        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            Some(current_epoch),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let no_late_error = result.is_ok()
            || result
                .as_ref()
                .err()
                .map(|es| {
                    !es.iter()
                        .any(|e| matches!(e, ValidationError::PoolRetirementTooLate { .. }))
                })
                .unwrap_or(true);
        assert!(
            no_late_error,
            "retirement exactly at e_max must NOT produce PoolRetirementTooLate, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 40 — Rule 1f: Conway stake registration deposit mismatch rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_conway_stake_reg_deposit_mismatch_rejected() {
        use dugite_primitives::transaction::Certificate;
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway+
        params.key_deposit = Lovelace(2_000_000);

        tx.body
            .certificates
            .push(Certificate::ConwayStakeRegistration {
                credential: dugite_primitives::credentials::Credential::VerificationKey(
                    Hash28::from_bytes([0x33u8; 28]),
                ),
                deposit: Lovelace(999_999), // Wrong deposit amount
            });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeRegistrationDepositMismatch { .. })),
            "ConwayStakeRegistration with wrong deposit must produce StakeRegistrationDepositMismatch, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 40b — Rule 1f (issue #785): the three combined register+delegate
    // certificates (RegStakeDeleg tag 11, VoteRegDeleg tag 12,
    // RegStakeVoteDeleg tag 13) must ALSO enforce deposit == key_deposit —
    // they decode in Haskell to the same `ConwayRegDelegCert` constructor
    // as `ConwayStakeRegistration` and go through the identical
    // `checkDepositAgainstPParams` check.
    // -----------------------------------------------------------------------
    #[test]
    fn test_reg_stake_deleg_deposit_mismatch_rejected() {
        use dugite_primitives::transaction::Certificate;
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway+
        params.key_deposit = Lovelace(2_000_000);

        tx.body.certificates.push(Certificate::RegStakeDeleg {
            credential: Credential::VerificationKey(Hash28::from_bytes([0x51u8; 28])),
            pool_hash: Hash28::from_bytes([0x52u8; 28]),
            deposit: Lovelace(999_999), // Wrong deposit amount
        });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeRegistrationDepositMismatch { .. })),
            "RegStakeDeleg with wrong deposit must produce StakeRegistrationDepositMismatch, got {errors:?}"
        );
    }

    #[test]
    fn test_reg_stake_vote_deleg_deposit_mismatch_rejected() {
        use dugite_primitives::transaction::{Certificate, DRep};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway+
        params.key_deposit = Lovelace(2_000_000);

        tx.body.certificates.push(Certificate::RegStakeVoteDeleg {
            credential: Credential::VerificationKey(Hash28::from_bytes([0x53u8; 28])),
            pool_hash: Hash28::from_bytes([0x54u8; 28]),
            drep: DRep::Abstain,
            deposit: Lovelace(1), // Wrong deposit amount
        });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeRegistrationDepositMismatch { .. })),
            "RegStakeVoteDeleg with wrong deposit must produce StakeRegistrationDepositMismatch, got {errors:?}"
        );
    }

    #[test]
    fn test_vote_reg_deleg_deposit_mismatch_rejected() {
        use dugite_primitives::transaction::{Certificate, DRep};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway+
        params.key_deposit = Lovelace(2_000_000);

        tx.body.certificates.push(Certificate::VoteRegDeleg {
            credential: Credential::VerificationKey(Hash28::from_bytes([0x55u8; 28])),
            drep: DRep::NoConfidence,
            deposit: Lovelace(0), // Wrong deposit amount
        });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeRegistrationDepositMismatch { .. })),
            "VoteRegDeleg with wrong deposit must produce StakeRegistrationDepositMismatch, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 41 — Rule 1g: Conway stake deregistration refund mismatch rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_conway_stake_dereg_refund_mismatch_rejected() {
        use dugite_primitives::transaction::Certificate;

        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway+
        params.key_deposit = Lovelace(2_000_000);

        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0x44u8; 28],
        ));
        let cred_hash = cred.to_typed_hash32();

        // Record the stored deposit for this credential.
        let mut stake_key_deposits = imbl::HashMap::new();
        stake_key_deposits.insert(cred_hash, 2_000_000u64);

        tx.body
            .certificates
            .push(Certificate::ConwayStakeDeregistration {
                credential: cred,
                refund: Lovelace(1_000_000), // Wrong refund amount
            });

        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,                      // slot_config
            None,                      // registered_pools
            None,                      // current_treasury
            None,                      // reward_accounts
            None,                      // current_epoch
            None,                      // registered_dreps
            None,                      // registered_vrf_keys
            None,                      // node_network
            None,                      // committee_members
            None,                      // committee_resigned
            Some(&stake_key_deposits), // stake_key_deposits
            None,                      // constitution_script_hash
            None,                      // vote_delegations
        )
        .unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })),
            "ConwayStakeDeregistration with wrong refund must produce StakeDeregistrationRefundMismatch, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 41b — Rule 1g (issue #811): an UNREGISTERED credential's dereg
    // refund must NOT produce StakeDeregistrationRefundMismatch. Haskell's
    // `ConwayUnRegCert` binds `Nothing` for an unregistered credential and
    // skips the refund-mismatch predicate entirely.
    // -----------------------------------------------------------------------
    #[test]
    fn test_conway_stake_dereg_unregistered_no_refund_mismatch() {
        use dugite_primitives::transaction::Certificate;

        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway+
        params.key_deposit = Lovelace(2_000_000);

        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0x45u8; 28],
        ));

        // stake_key_deposits is present but does NOT contain this
        // credential — simulating an unregistered stake credential.
        let stake_key_deposits: imbl::HashMap<Hash32, u64> = imbl::HashMap::new();

        tx.body
            .certificates
            .push(Certificate::ConwayStakeDeregistration {
                credential: cred,
                refund: Lovelace(1_000_000), // Differs from key_deposit
            });

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,                      // slot_config
            None,                      // registered_pools
            None,                      // current_treasury
            None,                      // reward_accounts
            None,                      // current_epoch
            None,                      // registered_dreps
            None,                      // registered_vrf_keys
            None,                      // node_network
            None,                      // committee_members
            None,                      // committee_resigned
            Some(&stake_key_deposits), // stake_key_deposits (present, credential absent)
            None,                      // constitution_script_hash
            None,                      // vote_delegations
        );
        let has_refund_mismatch = matches!(&result, Err(errors) if errors
            .iter()
            .any(|e| matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })));
        assert!(
            !has_refund_mismatch,
            "Unregistered credential must not produce StakeDeregistrationRefundMismatch, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 42 — Rule 1h: pool cost below min_pool_cost rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_cost_below_min_pool_cost_rejected() {
        use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.min_pool_cost = Lovelace(340_000_000); // 340 ADA min

        tx.body
            .certificates
            .push(Certificate::PoolRegistration(PoolParams {
                operator: Hash28::from_bytes([0x55u8; 28]),
                vrf_keyhash: Hash32::from_bytes([0x66u8; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(100_000_000), // Below min
                margin: Rational {
                    numerator: 1,
                    denominator: 100,
                },
                reward_account: {
                    let mut acct = vec![0xE1u8];
                    acct.extend_from_slice(&[0x77u8; 28]);
                    acct
                },
                pool_owners: vec![],
                relays: vec![],
                pool_metadata: None,
                bls_key: None,
            }));

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakePoolCostTooLow { .. })),
            "pool cost below min_pool_cost must produce StakePoolCostTooLow, got {errors:?}"
        );
    }

    /// The metadata hash rule on a whole transaction, by protocol version: the failure carries
    /// the size on the wire, and at 4.0 and below a long hash is valid.
    #[test]
    fn a_long_pool_metadata_hash_is_refused_above_protocol_version_4_0_only() {
        use dugite_primitives::transaction::PoolMetadata;
        for (pv, len, refused) in [
            ((3, 0), 64, false),
            ((4, 0), 33, false),
            ((4, 1), 33, true),
            ((5, 0), 33, true),
            ((10, 0), 64, true),
            ((10, 0), 32, false),
            ((10, 0), 0, false),
        ] {
            let (utxo_set, mut tx) = make_pool_registration_tx(0, 1);
            let Some(Certificate::PoolRegistration(pool)) = tx.body.certificates.last_mut() else {
                panic!("the helper registers a pool");
            };
            pool.pool_metadata = Some(PoolMetadata {
                url: "https://p.example".to_string(),
                hash: vec![0xab; len],
            });
            let mut params = ProtocolParameters::mainnet_defaults();
            (params.protocol_version_major, params.protocol_version_minor) = pv;
            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .err()
                .unwrap_or_default();
            let sizes: Vec<usize> = errors
                .iter()
                .filter_map(|e| match e {
                    ValidationError::PoolMedataHashTooBig { hash_size, .. } => Some(*hash_size),
                    _ => None,
                })
                .collect();
            let expected = if refused { vec![len] } else { vec![] };
            assert_eq!(sizes, expected, "{len} bytes at {pv:?}: {errors:?}");
        }
    }

    /// The POOL rule runs only for a transaction that passed phase 2 (`Conway/Rules/Ledger.hs`
    /// L376-437: CERTS is inside the `Phase2Valid` branch), and it does not stop at its first
    /// failure: a long metadata hash and a low cost are both reported.
    #[test]
    fn a_long_pool_metadata_hash_is_judged_with_the_cost_and_only_if_phase_2_passed() {
        use dugite_primitives::transaction::PoolMetadata;
        let (utxo_set, mut tx) = make_pool_registration_tx(0, 1);
        let Some(Certificate::PoolRegistration(pool)) = tx.body.certificates.last_mut() else {
            panic!("the helper registers a pool");
        };
        pool.cost = Lovelace(1);
        pool.pool_metadata = Some(PoolMetadata {
            url: "https://p.example".to_string(),
            hash: vec![0xab; 33],
        });
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        for (is_valid, reported) in [(true, 1), (false, 0)] {
            tx.is_valid = is_valid;
            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .err()
                .unwrap_or_default();
            let count = |f: fn(&ValidationError) -> bool| errors.iter().filter(|e| f(e)).count();
            assert_eq!(
                (
                    count(|e| matches!(e, ValidationError::PoolMedataHashTooBig { .. })),
                    count(|e| matches!(e, ValidationError::StakePoolCostTooLow { .. })),
                ),
                (reported, reported),
                "is_valid {is_valid}: {errors:?}"
            );
        }
    }

    /// Phase-1 failures of `tx` on a ledger configured for `network`.
    fn errors_on_network(
        tx: &Transaction,
        utxo_set: &UtxoSet,
        params: &ProtocolParameters,
        network: NetworkId,
    ) -> Vec<ValidationError> {
        validate_transaction_with_pools(
            tx,
            utxo_set,
            params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(network),
            None,
            None,
            None,
            None, // constitution_script_hash
            None, // vote_delegations
        )
        .err()
        .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Test 43 — a pool reward account on the wrong network is Haskell's
    // `WrongNetworkPOOL` (reward account vs the LEDGER's network). The body's
    // network id is compared with the ledger's network only
    // (`WrongNetworkInTxBody`), never with the reward account.
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_reward_account_wrong_network_is_wrong_network_pool() {
        use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();

        // A mainnet body, on a mainnet ledger, registering a pool whose
        // reward account is on testnet (header 0xE0, bit 0 = 0).
        tx.body.network_id = Some(1);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(PoolParams {
                operator: Hash28::from_bytes([0x88u8; 28]),
                vrf_keyhash: Hash32::from_bytes([0x99u8; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin: Rational {
                    numerator: 1,
                    denominator: 100,
                },
                reward_account: {
                    let mut acct = vec![0xE0u8]; // TESTNET key reward addr
                    acct.extend_from_slice(&[0xAAu8; 28]);
                    acct
                },
                pool_owners: vec![],
                relays: vec![],
                pool_metadata: None,
                bls_key: None,
            }));

        let errors = errors_on_network(&tx, &utxo_set, &params, NetworkId::Mainnet);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::WrongNetworkPool { .. })),
            "a testnet reward account on mainnet must produce WrongNetworkPool, got {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::WrongNetworkInTxBody { .. })),
            "the body declares the ledger's network, so no WrongNetworkInTxBody, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 44 — a body declaring mainnet on a testnet ledger whose outputs
    // are on testnet: Haskell reports `WrongNetworkInTxBody` only. Outputs are
    // compared with the ledger's network (`WrongNetwork`), not with the body.
    // -----------------------------------------------------------------------
    #[test]
    fn test_body_network_id_is_compared_with_the_ledger_not_the_outputs() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        tx.body.network_id = Some(1);
        tx.body.outputs[0].address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0xBBu8; 28])),
        });
        // The tx's only output is now on testnet, so on a testnet ledger the
        // body's network id is the only network failure.
        let errors = errors_on_network(&tx, &utxo_set, &params, NetworkId::Testnet);
        let network_errors: Vec<_> = errors
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ValidationError::WrongNetworkInTxBody { .. }
                        | ValidationError::WrongNetworkInOutput { .. }
                )
            })
            .collect();
        assert!(
            matches!(
                network_errors.as_slice(),
                [ValidationError::WrongNetworkInTxBody {
                    expected: NetworkId::Testnet,
                    supplied: NetworkId::Mainnet,
                }]
            ),
            "expected exactly WrongNetworkInTxBody {{Testnet, Mainnet}}, got {errors:?}"
        );
        // Same tx, network id matching the ledger: no network failure.
        tx.body.network_id = Some(0);
        let errors = errors_on_network(&tx, &utxo_set, &params, NetworkId::Testnet);
        assert!(
            !errors.iter().any(|e| matches!(
                e,
                ValidationError::WrongNetworkInTxBody { .. }
                    | ValidationError::WrongNetworkInOutput { .. }
            )),
            "a matching network id must not fail, got {errors:?}"
        );
    }

    /// UTXO runs for both `is_valid` tags; this is not a certificate rule.
    #[test]
    fn test_wrong_network_in_tx_body_runs_for_both_tags() {
        let e = ValidationError::WrongNetworkInTxBody {
            expected: NetworkId::Testnet,
            supplied: NetworkId::Mainnet,
        };
        assert!(!e.runs_only_for_valid_tx(dugite_primitives::era::Era::Conway));
    }

    // -----------------------------------------------------------------------
    // Test 45 — Rule 1c: auxiliary data hash present but no data rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_auxiliary_data_hash_present_without_data_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();

        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xCCu8; 32]));
        tx.auxiliary_data = None;

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::AuxiliaryDataHashWithoutData)),
            "auxiliary_data_hash with no data must produce AuxiliaryDataHashWithoutData, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 46 — Rule 9: reference input not found in UTxO rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_reference_input_not_found_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();

        // Add a reference input that doesn't exist in the UTxO set.
        tx.body.reference_inputs.push(TransactionInput {
            transaction_id: Hash32::from_bytes([0xDDu8; 32]),
            index: 0,
        });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))),
            "missing reference input must produce BadInputsUTxO, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 47 — Rule 10: required signer with NO vkey witnesses at all
    // -----------------------------------------------------------------------
    #[test]
    fn test_required_signer_no_witnesses_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();

        // Add a required signer (padded to Hash32).
        let required_keyhash = Hash32::from_bytes({
            let mut b = [0u8; 32];
            b[..28].copy_from_slice(&[0xEEu8; 28]);
            b
        });
        tx.body.required_signers.push(required_keyhash);
        tx.witness_set.vkey_witnesses = vec![]; // No witnesses at all

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRequiredSigner(_))),
            "required signer with no witnesses must produce MissingRequiredSigner, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 48 — Rule 1d: ConwayStakeRegistration in pre-Conway era rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_conway_cert_in_pre_conway_era_rejected() {
        use dugite_primitives::transaction::Certificate;
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage — pre-Conway

        tx.body
            .certificates
            .push(Certificate::ConwayStakeRegistration {
                credential: Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28])),
                deposit: Lovelace(2_000_000),
            });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        // Era gating check should fire for Conway-only cert in pre-Conway era
        assert!(
            !errors.is_empty(),
            "Conway-only cert in pre-Conway era must produce at least one validation error"
        );
    }

    // -----------------------------------------------------------------------
    // Test 49 — Rule 2: value not conserved (output > input - fee)
    // -----------------------------------------------------------------------
    #[test]
    fn test_value_not_conserved_output_too_high() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // Inflate the output past what inputs allow.
        tx.body.outputs[0].value = Value::lovelace(9_900_000); // was 9_800_000; now creates 100k shortfall
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "output too high must produce ValueNotConserved, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 50 — Rule 3: value not conserved (output < input - fee, lovelace lost)
    // -----------------------------------------------------------------------
    #[test]
    fn test_value_not_conserved_lovelace_lost() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // Deflate output — lovelace disappears.
        tx.body.outputs[0].value = Value::lovelace(9_700_000); // was 9_800_000
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "lovelace lost (output too low) must produce ValueNotConserved, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 51 — governance proposal deposit mismatch (Conway, Rule 2-adjacent)
    // -----------------------------------------------------------------------
    #[test]
    fn test_proposal_deposit_incorrect_rejected() {
        use dugite_primitives::transaction::{GovAction, ProposalProcedure};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        params.gov_action_deposit = Lovelace(100_000_000_000);

        tx.body.proposal_procedures.push(ProposalProcedure {
            deposit: Lovelace(1_000_000), // Wrong deposit
            return_addr: vec![0u8; 29],
            gov_action: GovAction::InfoAction,
            anchor: dugite_primitives::transaction::Anchor {
                url: "https://example.com".to_string(),
                data_hash: Hash32::ZERO,
            },
        });

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ProposalDepositIncorrect { .. })),
            "wrong proposal deposit must produce ProposalDepositIncorrect, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 52 — Rule 5: output below min UTxO value rejected
    // -----------------------------------------------------------------------
    #[test]
    fn test_output_below_min_utxo_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // Set output to 1 lovelace — far below any min UTxO.
        let conserved_fee = tx.body.fee.0;
        tx.body.outputs[0].value = Value::lovelace(1);
        // Add the remainder back as fee to conserve value.
        tx.body.fee.0 = 10_000_000 - 1;
        let _ = conserved_fee; // avoid warning
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::OutputTooSmall { .. })),
            "output below min UTxO must produce OutputTooSmall, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 52b — Rule 5: collateral_return below min UTxO rejected (18d)
    //
    // Haskell's `validateOutputTooSmallUTxO` folds over
    // `allSizedOutputsTxBodyF` = outputs + collateral return; before this
    // check dugite validated only `body.outputs` and ACCEPTED a dust return
    // output Haskell rejects. The sentinel index distinguishes it so the
    // wire layer can re-encode the right output.
    // -----------------------------------------------------------------------
    #[test]
    fn test_collateral_return_below_min_utxo_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        let mut col_ret = tx.body.outputs[0].clone();
        col_ret.value = Value::lovelace(1);
        col_ret.raw_cbor = None;
        tx.body.collateral_return = Some(col_ret);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::OutputTooSmall {
                    output_index: crate::validation::COLLATERAL_RETURN_OUTPUT_INDEX,
                    ..
                }
            )),
            "dust collateral_return must produce OutputTooSmall with the sentinel index, got {errors:?}"
        );
        // RED half: a comfortable return output must NOT trip the check.
        let mut ok_ret = tx.body.outputs[0].clone();
        ok_ret.value = Value::lovelace(5_000_000);
        ok_ret.raw_cbor = None;
        tx.body.collateral_return = Some(ok_ret);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::OutputTooSmall {
                        output_index: crate::validation::COLLATERAL_RETURN_OUTPUT_INDEX,
                        ..
                    }
                )),
                "well-funded collateral_return must not be flagged, got {errors:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Test 53 — Rule 5: output exactly at min UTxO passes
    // -----------------------------------------------------------------------
    #[test]
    fn test_output_at_min_utxo_passes() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();
        // The fixture output is `{0: <29-byte enterprise addr>, 1: <u32 coin>}`:
        // map(1) + key(1) + bytes header(2) + 29 + key(1) + coin(5) = 39 bytes.
        let min_utxo = params.min_utxo_for_output_size(39).0;
        // We need total output + fee == 10_000_000
        if min_utxo + 200_000 <= 10_000_000 {
            tx.body.outputs[0].value = Value::lovelace(min_utxo);
            tx.body.fee = Lovelace(10_000_000 - min_utxo);
        }
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let no_small_error = result.is_ok()
            || result
                .as_ref()
                .err()
                .map(|es| {
                    !es.iter()
                        .any(|e| matches!(e, ValidationError::OutputTooSmall { .. }))
                })
                .unwrap_or(true);
        assert!(
            no_small_error,
            "output exactly at min UTxO must NOT produce OutputTooSmall, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // #919 regression: Rule 5 must dispatch per-era, not apply the Babbage
    // serialized-size formula unconditionally. `make_valid_tx()` carries
    // input=10_000_000, so output + fee must sum to 10_000_000 to keep Rule 3
    // (value conservation) satisfied while varying the output/fee split.
    // -----------------------------------------------------------------------

    /// Shelley (PV2): the #919 repro shape — an ~84-byte-serialized output of
    /// exactly the flat `minUTxOValue` (1_000_000) must pass. Pre-fix, dugite
    /// applied the Babbage formula and demanded 1_051_640 instead.
    #[test]
    fn test_shelley_flat_min_utxo_exactly_one_million_passes() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 2;
        params.min_utxo_value = Lovelace(1_000_000);
        tx.body.outputs[0].value = Value::lovelace(1_000_000);
        tx.body.fee = Lovelace(9_000_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Shelley output at exactly the flat minUTxOValue must pass, got {result:?}"
        );
    }

    /// Shelley (PV2): one lovelace below the flat minimum must still reject
    /// (Haskell's comparison is strict `<`, so exactly-equal passes but one
    /// below does not).
    #[test]
    fn test_shelley_flat_min_utxo_one_below_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 2;
        params.min_utxo_value = Lovelace(1_000_000);
        tx.body.outputs[0].value = Value::lovelace(999_999);
        tx.body.fee = Lovelace(9_000_001);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::OutputTooSmall { minimum: 1_000_000, .. })),
            "output one below the flat minUTxOValue must produce OutputTooSmall{{minimum:1_000_000}}, got {errors:?}"
        );
    }

    /// Allegra (PV3): same flat dispatch as Shelley.
    #[test]
    fn test_allegra_flat_min_utxo_passes() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 3;
        params.min_utxo_value = Lovelace(1_000_000);
        tx.body.outputs[0].value = Value::lovelace(1_000_000);
        tx.body.fee = Lovelace(9_000_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Allegra output at exactly the flat minUTxOValue must pass, got {result:?}"
        );
    }

    /// Mary (PV4), ada-only output: flat dispatch, value-size formula never
    /// consulted.
    #[test]
    fn test_mary_ada_only_flat_min_utxo_passes() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 4;
        params.min_utxo_value = Lovelace(1_000_000);
        tx.body.outputs[0].value = Value::lovelace(1_000_000);
        tx.body.fee = Lovelace(9_000_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Mary ada-only output at exactly the flat minUTxOValue must pass, got {result:?}"
        );
    }

    /// Mary (PV4), multi-asset output: `scaledMinDeposit` must scale by
    /// `mary_value_size`, not the flat value. A single 0-byte-named asset
    /// scales the minimum to 1_407_406 (oracle golden, see
    /// `dugite-primitives::value::tests::mary_value_size_one_policy_one_zero_byte_asset_name`).
    /// The multi-asset is placed directly in the spent UTxO (not minted) so
    /// Rule 3c's script-witness requirement is not in play.
    #[test]
    fn test_mary_multi_asset_scaled_min_utxo() {
        let (mut utxo_set, mut tx, input) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 4;
        params.min_utxo_value = Lovelace(1_000_000);

        let policy = Hash28::from_bytes([0x11u8; 28]);
        let asset = AssetName::empty();

        // Give the spent UTxO the same multi-asset bundle the output carries,
        // so Rule 3b (multi-asset conservation) is satisfied without minting.
        let mut funded = TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        funded
            .value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 1);
        utxo_set.insert(input.clone(), funded);

        // One below the scaled minimum (1_407_406) must reject.
        tx.body.outputs[0].value = Value::lovelace(1_407_405);
        tx.body.outputs[0]
            .value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 1);
        tx.body.fee = Lovelace(10_000_000 - 1_407_405);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::OutputTooSmall {
                    minimum: 1_407_406,
                    ..
                }
            )),
            "expected OutputTooSmall{{minimum:1_407_406}}, got {errors:?}"
        );

        // Exactly at the scaled minimum must pass.
        tx.body.outputs[0].value = Value::lovelace(1_407_406);
        tx.body.outputs[0]
            .value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 1);
        tx.body.fee = Lovelace(10_000_000 - 1_407_406);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "output exactly at the Mary scaled minimum must pass, got {result:?}"
        );
    }

    /// Alonzo (PV5), ada-only, no datum hash: `utxoEntrySize * coinsPerUTxOWord`
    /// with NO ada-only short-circuit — oracle golden 999_978.
    #[test]
    fn test_alonzo_ada_only_no_datum_golden_min_utxo() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 5;
        params.coins_per_utxo_word = Lovelace(34_482);
        tx.body.outputs[0].value = Value::lovelace(999_978);
        tx.body.fee = Lovelace(10_000_000 - 999_978);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Alonzo ada-only output at the golden minimum (999_978) must pass, got {result:?}"
        );

        tx.body.outputs[0].value = Value::lovelace(999_977);
        tx.body.fee = Lovelace(10_000_000 - 999_977);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::OutputTooSmall {
                    minimum: 999_978,
                    ..
                }
            )),
            "expected OutputTooSmall{{minimum:999_978}}, got {errors:?}"
        );
    }

    /// Alonzo (PV6), ada-only WITH a datum hash: `dataHashSize` adds 10
    /// words — oracle golden 1_344_798.
    #[test]
    fn test_alonzo_ada_only_with_datum_hash_golden_min_utxo() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 6;
        params.coins_per_utxo_word = Lovelace(34_482);
        tx.body.outputs[0].datum = OutputDatum::DatumHash(Hash32::ZERO);
        tx.body.outputs[0].value = Value::lovelace(1_344_798);
        tx.body.fee = Lovelace(10_000_000 - 1_344_798);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Alonzo output with datum hash at the golden minimum (1_344_798) must pass, got {result:?}"
        );
    }

    /// Babbage (PV7): unchanged serialized-size formula (regression guard —
    /// the per-era dispatch must not alter Babbage/Conway behavior).
    #[test]
    fn test_babbage_serialized_size_formula_unchanged() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 7;
        // Fixture output `{0: <29-byte enterprise addr>, 1: <u32 coin>}` is
        // map(1) + key(1) + bytes header(2) + 29 + key(1) + coin(5) = 39 bytes.
        let min_utxo = params.min_utxo_for_output_size(39).0;
        if min_utxo + 200_000 <= 10_000_000 {
            tx.body.outputs[0].value = Value::lovelace(min_utxo);
            tx.body.fee = Lovelace(10_000_000 - min_utxo);
        }
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        let no_small_error = result.is_ok()
            || result
                .as_ref()
                .err()
                .map(|es| {
                    !es.iter()
                        .any(|e| matches!(e, ValidationError::OutputTooSmall { .. }))
                })
                .unwrap_or(true);
        assert!(
            no_small_error,
            "Babbage output at the serialized-size minimum must NOT produce OutputTooSmall, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 54 — pool_metadata_hash_too_big helper: Alonzo+ gating
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_metadata_hash_too_big_helper_alonzo_gating() {
        use super::is_pool_metadata_hash_too_big;

        // Pre-Alonzo (pv_major <= 4): any size accepted
        assert!(
            !is_pool_metadata_hash_too_big(&[0u8; 64], (4, 0)),
            "Pre-Alonzo must not enforce hash size cap"
        );
        // Alonzo+ (pv_major > 4), size exactly 32: accepted
        assert!(
            !is_pool_metadata_hash_too_big(&[0u8; 32], (5, 0)),
            "Alonzo+, size=32 must pass"
        );
        // Alonzo+ (pv_major > 4), size > 32: rejected
        assert!(
            is_pool_metadata_hash_too_big(&[0u8; 33], (5, 0)),
            "Alonzo+, size=33 must be flagged as too big"
        );
    }

    // -----------------------------------------------------------------------
    // Test 55 — an unreadable Byron output payload FAILS CLOSED
    //
    // Haskell cannot hold such an output at all (`decodeBootstrapAddress`
    // rejects it), so the rule must not read "cannot measure" as "within the
    // cap". Previously this test pinned the opposite (silent pass).
    // -----------------------------------------------------------------------
    #[test]
    fn test_boot_addr_attrs_unreadable_byron_payload_is_flagged() {
        use super::output_boot_addr_attrs_too_big_indices;
        use dugite_primitives::address::{Address, ByronAddress};

        let mk = |payload: Vec<u8>| dugite_primitives::transaction::TransactionOutput {
            address: Address::Byron(ByronAddress { payload }),
            value: Value::lovelace(1_000_000),
            datum: dugite_primitives::transaction::OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let readable = dugite_primitives::transaction::TransactionOutput {
            address: crate::byron_fixture::address(),
            ..mk(vec![])
        };
        let outputs = vec![
            readable,
            mk(vec![0x82, 0x00, 0x01]),
            mk(vec![0u8; 32]),
            mk(vec![]),
        ];
        assert_eq!(
            output_boot_addr_attrs_too_big_indices(&outputs),
            vec![1, 2, 3],
            "only the readable Byron output may pass"
        );
    }

    // -----------------------------------------------------------------------
    // Test 56 — extract_reward_credential: key-hash type
    // -----------------------------------------------------------------------
    #[test]
    fn test_extract_reward_credential_key_hash() {
        use super::extract_reward_credential;

        // Header 0xE1 (mainnet key reward addr) → VerificationKey
        let mut account = vec![0xE1u8];
        account.extend_from_slice(&[0x42u8; 28]);
        let cred = extract_reward_credential(&account);
        assert!(
            matches!(cred, Some(Credential::VerificationKey(_))),
            "0xE1 header must yield VerificationKey credential"
        );
    }

    // -----------------------------------------------------------------------
    // Test 57 — extract_reward_credential: script type
    // -----------------------------------------------------------------------
    #[test]
    fn test_extract_reward_credential_script_hash() {
        use super::extract_reward_credential;

        // Header 0xF1 (mainnet script reward addr) → Script
        let mut account = vec![0xF1u8];
        account.extend_from_slice(&[0x55u8; 28]);
        let cred = extract_reward_credential(&account);
        assert!(
            matches!(cred, Some(Credential::Script(_))),
            "0xF1 header must yield Script credential"
        );
    }

    // -----------------------------------------------------------------------
    // Test 58 — extract_reward_credential: too-short address returns None
    // -----------------------------------------------------------------------
    #[test]
    fn test_extract_reward_credential_too_short_returns_none() {
        use super::extract_reward_credential;

        let short = vec![0xE1u8; 10]; // Only 10 bytes, need >= 29
        let cred = extract_reward_credential(&short);
        assert!(cred.is_none(), "Too-short reward account must return None");
    }

    // -----------------------------------------------------------------------
    // Test 59 — is_pool_metadata_hash_too_big: pv_major=4 (threshold boundary)
    // -----------------------------------------------------------------------
    #[test]
    fn test_pool_metadata_hash_not_too_big_at_pv4() {
        use super::is_pool_metadata_hash_too_big;
        // pv_major == 4 is NOT > 4, so even oversized hashes are accepted.
        assert!(
            !is_pool_metadata_hash_too_big(&[0u8; 100], (4, 0)),
            "pv_major=4 must not enforce the hash size cap"
        );
        assert!(
            is_pool_metadata_hash_too_big(&[0u8; 100], (5, 0)),
            "pv_major=5 must enforce the hash size cap for hash > 32 bytes"
        );
    }

    #[test]
    fn test_pool_medata_no_metadata_passes() {
        // The aggregate validator skips the check when `pool_metadata`
        // is `None`. Build a registration without metadata and confirm
        // no `PoolMedataHashTooBig` error is produced.
        use dugite_primitives::transaction::{Certificate, PoolParams, Rational};

        let (mut utxo_set, mut tx, _) = make_valid_tx();
        // Reuse the existing baseline — it has no certificates. Add one
        // pool registration without metadata.
        let pool_params = PoolParams {
            operator: Hash28::from_bytes([0x11u8; 28]),
            vrf_keyhash: Hash32::from_bytes([0x22u8; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator: 1,
                denominator: 100,
            },
            // Reward account on testnet (header byte 0xE0).
            reward_account: {
                let mut acct = vec![0xE0];
                acct.extend_from_slice(&[0x33u8; 28]);
                acct
            },
            pool_owners: vec![],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        };
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(pool_params));

        // Top up inputs so the (now larger) pool deposit balances; the
        // pool deposit is 500 ADA on mainnet defaults. Rather than
        // reshape the fixture, we just inspect the error list and
        // assert the predicate did not fire — other balance/witness
        // errors are tolerated.
        let _ = &mut utxo_set; // silence unused-mut warning under cfg branches
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolMedataHashTooBig { .. })),
            "expected no PoolMedataHashTooBig, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // D9 / audit #544: Malformed vkeys must not satisfy required-signer check
    //
    // A fabricated 1-byte vkey whose blake2b_224 happens to equal a required
    // signer's keyhash must NOT satisfy rule 10.  Before the D9 fix, the
    // vkey_witness_hashes set included hashes of malformed vkeys, allowing a
    // tx with `vkey=[0x01]` and `required_signer = blake2b_224([0x01])` to
    // pass phase-1 with zero cryptographic verification.
    // -----------------------------------------------------------------------

    /// D9: blake2b_224 of a 1-byte vkey must not satisfy a required-signer check.
    /// Haskell rejects any non-32-byte vkey at `rawDeserialiseVerKeyDSIGN` time;
    /// Dugite must reject it at the hashing filter (rule 9b/10).
    #[test]
    fn test_d9_malformed_vkey_cannot_satisfy_required_signer() {
        use dugite_primitives::hash::{blake2b_224, Hash32};

        // The malformed vkey is just one byte.
        let malformed_vkey = vec![0x01u8];
        let fabricated_keyhash = blake2b_224(&malformed_vkey);

        // Build the Hash32 form used in required_signers (zero-padded from 28 bytes).
        let mut hash32_bytes = [0u8; 32];
        hash32_bytes[..28].copy_from_slice(fabricated_keyhash.as_bytes());
        let required_signer = Hash32::from_bytes(hash32_bytes);

        let (utxo_set, mut tx, _) = make_valid_tx();
        // Set a required signer whose keyhash = blake2b_224([0x01])
        tx.body.required_signers = vec![required_signer];
        // Add a malformed vkey witness with the 1-byte vkey
        tx.witness_set
            .vkey_witnesses
            .push(dugite_primitives::transaction::VKeyWitness {
                vkey: malformed_vkey.clone(),
                signature: vec![0u8; 64],
            });

        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();

        // Must reject: the 1-byte vkey must not satisfy required_signer.
        // We expect either InvalidWitnessSignature (from rule 14) or
        // MissingRequiredSigner (from rule 10) — both are correct.
        let rejected = errors.iter().any(|e| {
            matches!(
                e,
                ValidationError::InvalidWitnessSignature(_)
                    | ValidationError::MissingRequiredSigner(_)
            )
        });
        assert!(
            rejected,
            "malformed 1-byte vkey must not satisfy required-signer check; errors: {errors:?}"
        );
    }

    /// D9 length-lattice: for all vkey sizes except 32, the required-signer check
    /// must reject (either via InvalidWitnessSignature or MissingRequiredSigner).
    #[test]
    fn test_d9_required_signer_length_lattice() {
        use dugite_primitives::hash::{blake2b_224, Hash32};

        for vkey_len in [0_usize, 1, 16, 31, 33, 64] {
            let malformed_vkey = vec![0xABu8; vkey_len];
            let fabricated_keyhash = blake2b_224(&malformed_vkey);
            let mut hash32_bytes = [0u8; 32];
            hash32_bytes[..28].copy_from_slice(fabricated_keyhash.as_bytes());
            let required_signer = Hash32::from_bytes(hash32_bytes);

            let (utxo_set, mut tx, _) = make_valid_tx();
            tx.body.required_signers = vec![required_signer];
            tx.witness_set
                .vkey_witnesses
                .push(dugite_primitives::transaction::VKeyWitness {
                    vkey: malformed_vkey,
                    signature: vec![0u8; 64],
                });

            let params = ProtocolParameters::mainnet_defaults();
            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .err()
                .unwrap_or_default();

            let rejected = errors.iter().any(|e| {
                matches!(
                    e,
                    ValidationError::InvalidWitnessSignature(_)
                        | ValidationError::MissingRequiredSigner(_)
                )
            });
            assert!(
                rejected,
                "vkey_len={vkey_len}: malformed vkey must not satisfy required-signer; errors={errors:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Test D8 — Rule 1i: pool reward account must be exactly 29 bytes
    // -----------------------------------------------------------------------
    #[test]
    fn test_d8_pool_reward_account_wrong_length_rejected() {
        use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
        // Test both too-short (28 bytes) and too-long (30 bytes) cases.
        for bad_len in [0usize, 1, 28, 30, 64] {
            let (utxo_set, mut tx, _) = make_valid_tx();
            let params = ProtocolParameters::mainnet_defaults();

            tx.body
                .certificates
                .push(Certificate::PoolRegistration(PoolParams {
                    operator: Hash28::from_bytes([0x88u8; 28]),
                    vrf_keyhash: Hash32::from_bytes([0x99u8; 32]),
                    pledge: Lovelace(0),
                    cost: Lovelace(340_000_000),
                    margin: Rational {
                        numerator: 1,
                        denominator: 100,
                    },
                    // Wrong-length reward account — one byte header (mainnet) + wrong tail.
                    reward_account: {
                        let mut acct = vec![0xE1u8]; // mainnet key reward addr header
                        acct.extend_from_slice(&vec![0xAA; bad_len.saturating_sub(1)]);
                        acct.truncate(bad_len);
                        acct
                    },
                    pool_owners: vec![],
                    relays: vec![],
                    pool_metadata: None,
                    bls_key: None,
                }));

            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::InvalidRewardAccount(_))),
                "reward_account of length {bad_len} must produce InvalidRewardAccount, got {errors:?}"
            );
        }
    }

    /// Length-lattice: exactly 29 bytes with a valid header must not produce
    /// InvalidRewardAccount (it may still fail for other reasons, but not D8).
    #[test]
    fn test_d8_pool_reward_account_exact_length_ok() {
        use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let params = ProtocolParameters::mainnet_defaults();

        // 29-byte mainnet key reward account — should NOT produce InvalidRewardAccount.
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(PoolParams {
                operator: Hash28::from_bytes([0x88u8; 28]),
                vrf_keyhash: Hash32::from_bytes([0x99u8; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin: Rational {
                    numerator: 1,
                    denominator: 100,
                },
                reward_account: {
                    let mut acct = vec![0xE1u8]; // mainnet key reward addr
                    acct.extend_from_slice(&[0xAA; 28]);
                    acct
                },
                pool_owners: vec![],
                relays: vec![],
                pool_metadata: None,
                bls_key: None,
            }));

        // May succeed or fail for other reasons (e.g. pool not registered) —
        // but must not fail with InvalidRewardAccount.
        match validate_transaction(&tx, &utxo_set, &params, 100, 300, None) {
            Ok(_) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::InvalidRewardAccount(_))),
                    "exactly 29-byte reward account must not produce InvalidRewardAccount, got {errors:?}"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tests — F3: Pool margin bounds validation (#546 security audit)
    //
    // Haskell `PoolMarginsInvalidPOOL` rejects:
    //   * denominator == 0 (division by zero)
    //   * numerator > denominator (margin > 100%)
    // -----------------------------------------------------------------------

    use dugite_primitives::transaction::{Certificate, PoolParams, Rational};

    fn make_pool_registration_tx(
        numerator: u64,
        denominator: u64,
    ) -> (crate::utxo::UtxoSet, Transaction) {
        let (mut utxo_set, mut tx, _) = make_valid_tx();
        // Add enough inputs to cover the pool deposit (500 ADA on mainnet)
        let extra_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xBBu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            extra_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(600_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.body.inputs.push(extra_input);
        // Update output to match new value: 10M + 600M - 500M_deposit - 200K_fee
        // For test purposes we just keep it simple: output = 5M, fee = 200K,
        // pool_deposit = 500M. The value check isn't relevant; we check margin.
        // We don't rebalance the tx body — we only check the PoolMarginInvalid error.

        let pool_params = PoolParams {
            operator: Hash28::from_bytes([0x11u8; 28]),
            vrf_keyhash: Hash32::from_bytes([0x22u8; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator,
                denominator,
            },
            reward_account: {
                let mut acct = vec![0xE0];
                acct.extend_from_slice(&[0x33u8; 28]);
                acct
            },
            pool_owners: vec![],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        };
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(pool_params));
        (utxo_set, tx)
    }

    /// Helper: validate a pool registration and check for PoolMarginInvalid.
    fn pool_margin_errors(numerator: u64, denominator: u64) -> Vec<ValidationError> {
        let (utxo_set, tx) = make_pool_registration_tx(numerator, denominator);
        let params = ProtocolParameters::mainnet_defaults();
        validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default()
    }

    #[test]
    fn test_pool_margin_zero_denominator_rejected() {
        let errors = pool_margin_errors(0, 0);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolMarginInvalid { denominator: 0, .. })),
            "expected PoolMarginInvalid with denominator=0, got {errors:?}"
        );
    }

    #[test]
    fn test_pool_margin_numerator_greater_than_denominator_rejected() {
        // margin = 101/100 > 1.0
        let errors = pool_margin_errors(101, 100);
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::PoolMarginInvalid {
                    numerator: 101,
                    denominator: 100,
                }
            )),
            "expected PoolMarginInvalid(101/100), got {errors:?}"
        );
    }

    #[test]
    fn test_pool_margin_exactly_one_accepted() {
        // margin = 1/1 == 1.0 (100%) — at the boundary, should NOT be rejected
        let errors = pool_margin_errors(1, 1);
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolMarginInvalid { .. })),
            "margin 1/1 must NOT be rejected as PoolMarginInvalid, got {errors:?}"
        );
    }

    #[test]
    fn test_pool_margin_zero_numerator_accepted() {
        // margin = 0/100 == 0.0 — valid lower bound
        let errors = pool_margin_errors(0, 100);
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolMarginInvalid { .. })),
            "margin 0/100 must NOT be rejected as PoolMarginInvalid, got {errors:?}"
        );
    }

    #[test]
    fn test_pool_margin_typical_5_percent_accepted() {
        // margin = 5/100 == 0.05 — typical SPO margin
        let errors = pool_margin_errors(5, 100);
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolMarginInvalid { .. })),
            "margin 5/100 must NOT be rejected as PoolMarginInvalid, got {errors:?}"
        );
    }

    #[test]
    fn test_pool_margin_max_u64_denominator_zero_numerator_accepted() {
        // 0/u64::MAX — valid (0%)
        let errors = pool_margin_errors(0, u64::MAX);
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolMarginInvalid { .. })),
            "margin 0/MAX must NOT be rejected as PoolMarginInvalid, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — F1: BootstrapWitness crypto verification (#546 security audit)
    //
    // Byron bootstrap witnesses carry 64-byte extended Ed25519 keys.
    // Verification uses vkey[0..32] (the scalar part) over the tx body hash.
    // Address binding: computed root must match the root in the Byron UTxO address.
    // -----------------------------------------------------------------------

    /// Build the wire bytes of a VALID Byron address (correct CRC, canonical
    /// encoding) whose root field is the given 28 bytes.
    fn synth_byron_addr_with_root(root28: &[u8; 28]) -> Vec<u8> {
        crate::byron_fixture::address_with_root(*root28).payload
    }

    /// Build a UTxO whose input address is a Byron address with the given root,
    /// plus a matching Transaction referencing that input.
    fn make_byron_utxo_tx_with_root(root28: &[u8; 28]) -> (UtxoSet, Transaction, TransactionInput) {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        let utxo_output = TransactionOutput {
            address: Address::Byron(dugite_primitives::address::ByronAddress {
                payload: synth_byron_addr_with_root(root28),
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(input.clone(), utxo_output);

        // Use make_valid_tx as a baseline and override the input/utxo
        let (_, mut tx, _) = make_valid_tx();
        tx.hash = Hash32::from_bytes([0xDDu8; 32]);
        tx.body.inputs = vec![input.clone()];
        tx.witness_set.bootstrap_witnesses = vec![];
        // `make_valid_tx` carries the fixture witness; these tests supply
        // (or deliberately withhold) their own.
        tx.witness_set.vkey_witnesses = vec![];
        (utxo_set, tx, input)
    }

    /// Compute the Byron address root from a 64-byte extended key and empty attributes.
    /// This mirrors `compute_bootstrap_root` (which is pub(super) for tests).
    fn compute_root_for_vkey64(vkey64: &[u8; 64]) -> [u8; 28] {
        super::compute_bootstrap_root(vkey64, &[0xa0]) // 0xa0 = CBOR empty map
            .expect("root computation must succeed")
    }

    // ------ Positive tests -------

    #[test]
    fn test_bootstrap_witness_valid_struct_invalid_sig_rejected() {
        // Structurally valid witness (vkey=32, sig=64, chain_code=32) but the
        // signature is all-zeros → fails Ed25519 verify. The XPub used for the
        // address root is vkey(32) || chain_code(32) = [0x55; 64], so binding
        // matches and the sig-verification failure is isolated.
        let xpub64 = [0x55u8; 64];
        let root28 = compute_root_for_vkey64(&xpub64);
        let (mut utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root28);
        // Replace the UTxO's address with a Byron address whose root does NOT match
        // (to isolate the sig-verification path from the address-binding path).
        let mismatched_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            mismatched_input,
            TransactionOutput {
                address: Address::Byron(dugite_primitives::address::ByronAddress {
                    payload: synth_byron_addr_with_root(&root28),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.witness_set.bootstrap_witnesses.push(BootstrapWitness {
            vkey: vec![0x55u8; 32],       // first 32 bytes of the XPub
            signature: vec![0u8; 64],     // invalid signature
            chain_code: vec![0x55u8; 32], // last 32 bytes of the XPub
            attributes: vec![0xa0],       // empty CBOR map
        });
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(_)
                    | ValidationError::InvalidWitnessKey { .. }
            )),
            "expected InvalidWitnessSignature for bad sig on valid-struct witness, got {errors:?}"
        );
    }

    // ------ Structural pre-flight: size checks -------

    /// 32 bytes is the CORRECT `bootstrap_witness` `public_key` size (Shelley
    /// CDDL `vkey = bytes .size 32`). A real Ed25519 signature over the tx-body
    /// hash MUST verify with no error; a tampered signature MUST be rejected.
    /// Cross-checks the Haskell `verifyBootstrapWit` semantics — the 32-byte
    /// `bwKey` is passed directly to Ed25519 verification.
    #[test]
    fn test_bootstrap_witness_valid_sig_accepted_tampered_rejected() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let vk = sk.verification_key().to_bytes().to_vec(); // 32 bytes
        let tx_hash = [0x11u8; 32];
        let sig = sk.sign(&tx_hash); // 64 bytes

        let good = BootstrapWitness {
            vkey: vk.clone(),
            signature: sig.clone(),
            chain_code: vec![0x07u8; 32],
            attributes: vec![0xa0],
        };
        assert!(
            super::verify_single_bootstrap_witness(&good, &tx_hash, 10).is_none(),
            "valid 32-byte-vkey bootstrap signature must verify"
        );

        // Tamper one signature byte → must be rejected (security: do not accept
        // forged bootstrap witnesses).
        let mut bad_sig = sig;
        bad_sig[0] ^= 0x01;
        let bad = BootstrapWitness {
            vkey: vk,
            signature: bad_sig,
            chain_code: vec![0x07u8; 32],
            attributes: vec![0xa0],
        };
        assert!(
            super::verify_single_bootstrap_witness(&bad, &tx_hash, 10).is_some(),
            "tampered bootstrap signature must be rejected"
        );
    }

    #[test]
    fn test_bootstrap_witness_31byte_vkey_rejected() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 31], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    #[test]
    fn test_bootstrap_witness_65byte_vkey_rejected() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 65], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    #[test]
    fn test_bootstrap_witness_0byte_vkey_rejected() {
        let errors = validate_with_bootstrap_witness(vec![], vec![0u8; 64]);
        assert_invalid_witness(&errors);
    }

    #[test]
    fn test_bootstrap_witness_63byte_sig_rejected() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 32], vec![0u8; 63]);
        assert_invalid_witness(&errors);
    }

    #[test]
    fn test_bootstrap_witness_65byte_sig_rejected() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 32], vec![0u8; 65]);
        assert_invalid_witness(&errors);
    }

    #[test]
    fn test_bootstrap_witness_0byte_sig_rejected() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 32], vec![]);
        assert_invalid_witness(&errors);
    }

    #[test]
    fn test_bootstrap_witness_both_wrong_size_rejected() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 63], vec![0u8; 63]);
        assert_invalid_witness(&errors);
    }

    /// Length-lattice property: across malformed sizes a bootstrap witness must
    /// produce `InvalidWitnessSignature`. The structurally-valid size is
    /// {vkey=32, sig=64}; here even that combination fails because the signature
    /// bytes are all-zero (so Ed25519 verification fails), so every cell errors.
    #[test]
    fn test_bootstrap_witness_length_lattice_rejected() {
        for vkey_len in [0usize, 1, 16, 31, 32, 33, 48, 63, 65, 128] {
            for sig_len in [0usize, 1, 32, 63, 65, 96, 128] {
                let errors =
                    validate_with_bootstrap_witness(vec![0xAAu8; vkey_len], vec![0u8; sig_len]);
                assert!(
                    errors.iter().any(|e| matches!(
                        e,
                        ValidationError::InvalidWitnessSignature(_)
                    )),
                    "bootstrap vkey_len={vkey_len} sig_len={sig_len}: expected InvalidWitnessSignature, got {errors:?}"
                );
            }
        }
    }

    /// Chain-code length check from PV 12: 32-byte vkey + 64-byte sig but a
    /// 31-byte chain_code is rejected FOR the chain code (the signature step is
    /// never reached).
    #[test]
    fn test_bootstrap_witness_short_chain_code_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set.bootstrap_witnesses.push(BootstrapWitness {
            vkey: vec![0xAAu8; 32],
            signature: vec![0u8; 64],
            chain_code: vec![0u8; 31], // wrong size
            attributes: vec![],
        });
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 12;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(m) if m.contains("malformed chain_code")
            )),
            "expected the chain_code rejection for a 31-byte chain_code at PV12, got {errors:?}"
        );
    }

    /// `instance DecCBOR ChainCode` (cardano-ledger f649f975,
    /// `Keys/Bootstrap.hs`) checks the length only under
    /// `whenDecoderVersionAtLeast (natVersion @12)`. Below PV 12 a chain code
    /// of any length decodes, so a witness with a valid signature is accepted.
    #[test]
    fn test_bootstrap_witness_chain_code_length_is_enforced_only_from_pv12() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let tx_hash = [0x22u8; 32];
        for len in [0usize, 1, 31, 33, 64] {
            let bw = BootstrapWitness {
                vkey: sk.verification_key().to_bytes().to_vec(),
                signature: sk.sign(&tx_hash),
                chain_code: vec![0x07u8; len],
                attributes: vec![0xa0],
            };
            for pv in [5, 6, 7, 8, 9, 10, 11] {
                assert!(
                    super::verify_single_bootstrap_witness(&bw, &tx_hash, pv).is_none(),
                    "chain_code len {len} at PV{pv}: Haskell decodes it, so no error"
                );
            }
            assert!(
                matches!(
                    super::verify_single_bootstrap_witness(&bw, &tx_hash, 12),
                    Some(ValidationError::InvalidWitnessSignature(m)) if m.contains("malformed chain_code")
                ),
                "chain_code len {len} at PV12 must be rejected"
            );
        }
        // A 32-byte chain code is fine at every version.
        let ok = BootstrapWitness {
            vkey: sk.verification_key().to_bytes().to_vec(),
            signature: sk.sign(&tx_hash),
            chain_code: vec![0x07u8; 32],
            attributes: vec![0xa0],
        };
        for pv in [8, 11, 12, 13] {
            assert!(super::verify_single_bootstrap_witness(&ok, &tx_hash, pv).is_none());
        }
    }

    /// Through `validate_transaction` for a BYRON input whose address root is
    /// rebuilt from a 31-byte chain code: the witness covers the input and its
    /// signature verifies, so it is accepted before PV12 and rejected at PV12.
    #[test]
    fn test_byron_input_with_non_32_byte_chain_code_witness_is_accepted_before_pv12() {
        use sha3::Digest as _;
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let vkey = sk.verification_key().to_bytes().to_vec();
        let chain_code = vec![0x22u8; 31];
        let attrs = vec![0xa0u8];
        let mut preimage = vec![0x83, 0x00, 0x82, 0x00, 0x58, 0x40];
        preimage.extend(&vkey);
        preimage.extend(&chain_code);
        preimage.extend(&attrs);
        let root = dugite_primitives::hash::blake2b_224(&sha3::Sha3_256::digest(&preimage)[..]);

        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(root.as_bytes());
        tx.witness_set.bootstrap_witnesses = vec![BootstrapWitness {
            vkey,
            signature: sk.sign(tx.hash.as_bytes()),
            chain_code,
            attributes: attrs,
        }];
        let witness_errors = |pv: u64| -> Vec<ValidationError> {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .err()
                .unwrap_or_default()
                .into_iter()
                .filter(|e| {
                    matches!(
                        e,
                        ValidationError::InvalidWitnessSignature(_)
                            | ValidationError::MissingInputWitness(_)
                    )
                })
                .collect()
        };
        for pv in [8, 9, 10, 11] {
            let errors = witness_errors(pv);
            assert!(errors.is_empty(), "PV{pv}: got {errors:?}");
        }
        let errors = witness_errors(12);
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(m) if m.contains("malformed chain_code")
            )),
            "PV12: got {errors:?}"
        );
    }

    /// The witness key hash for an odd-length chain code uses Haskell's
    /// CONSTANT prefix `83 00 82 00 58 40`, followed by the raw bytes, so it is
    /// a function of `prefix || vkey || chain_code || attributes` and not of a
    /// length computed from them.
    #[test]
    fn test_bootstrap_witness_key_hash_uses_the_constant_prefix_for_odd_chain_code() {
        use sha3::Digest as _;
        let (_, mut tx, _) = make_valid_tx();
        let vkey = vec![0x11u8; 32];
        let chain_code = vec![0x22u8; 31];
        let attrs = vec![0xa0u8];
        tx.witness_set.bootstrap_witnesses = vec![BootstrapWitness {
            vkey: vkey.clone(),
            signature: vec![0u8; 64],
            chain_code: chain_code.clone(),
            attributes: attrs.clone(),
        }];
        let mut preimage = vec![0x83, 0x00, 0x82, 0x00, 0x58, 0x40];
        preimage.extend(&vkey);
        preimage.extend(&chain_code);
        preimage.extend(&attrs);
        let expected = dugite_primitives::hash::blake2b_224(&sha3::Sha3_256::digest(&preimage)[..]);
        let got = super::bootstrap_witness_key_hashes(&tx);
        assert_eq!(got.len(), 1);
        assert!(
            got.contains(&expected),
            "got {got:?}, expected {expected:?}"
        );
    }

    /// Address binding failure: structurally valid witness but no matching Byron address in UTxO.
    #[test]
    fn test_bootstrap_witness_address_binding_mismatch_rejected() {
        // Build a Byron UTxO with root = all-zeros (doesn't match any real witness key)
        let mismatch_root = [0u8; 28];
        let (mut utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&mismatch_root);

        // Witness whose XPub (vkey || chain_code) derives a DIFFERENT root.
        let xpub64 = [0x42u8; 64];
        let computed_root = compute_root_for_vkey64(&xpub64);
        assert_ne!(
            computed_root, mismatch_root,
            "test setup: roots must differ"
        );

        // Replace UTxO address with mismatched root
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input,
            TransactionOutput {
                address: Address::Byron(dugite_primitives::address::ByronAddress {
                    payload: synth_byron_addr_with_root(&mismatch_root),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.witness_set.bootstrap_witnesses.push(BootstrapWitness {
            vkey: vec![0x42u8; 32],       // first 32 bytes of the XPub
            signature: vec![0u8; 64],     // sig fails too but binding is the point
            chain_code: vec![0x42u8; 32], // last 32 bytes of the XPub
            attributes: vec![0xa0],
        });
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(_)
                    | ValidationError::InvalidWitnessKey { .. }
            )),
            "expected InvalidWitnessSignature for address-binding mismatch, got {errors:?}"
        );
    }

    /// Error message for a malformed bootstrap witness includes both observed sizes.
    #[test]
    fn test_bootstrap_witness_malformed_error_message_includes_sizes() {
        let errors = validate_with_bootstrap_witness(vec![0xAAu8; 32], vec![0u8; 63]);
        let msg = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::InvalidWitnessSignature(s) => Some(s.clone()),
                _ => None,
            })
            .expect("InvalidWitnessSignature not found");
        assert!(
            msg.contains("32") && msg.contains("63"),
            "error message must include observed sizes (32, 63): {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — a Byron input is covered by EITHER witness kind (#1259)
    //
    // cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
    // `inputAuthors` needs `bootstrapKeyHash bootAddr` (the raw Byron root) and
    // `keyHashWitnessesTxWits` provides `witVKeyHash` UNION `bootstrapWitKeyHash`.
    // So `blake2b_224(vkey) == root` covers the input; so does a bootstrap
    // witness that rebuilds the root; nothing else does.
    // -----------------------------------------------------------------------

    fn root_of_vkey(vk: &[u8]) -> [u8; 28] {
        *dugite_primitives::hash::blake2b_224(vk).as_bytes()
    }

    fn vkey_witness_for(
        sk: &dugite_crypto::keys::PaymentSigningKey,
        tx_hash: &Hash32,
    ) -> VKeyWitness {
        VKeyWitness {
            vkey: sk.verification_key().to_bytes().to_vec(),
            signature: sk.sign(tx_hash.as_bytes()),
        }
    }

    fn byron_errors(utxo_set: &UtxoSet, tx: &Transaction) -> Vec<ValidationError> {
        validate_transaction(
            tx,
            utxo_set,
            &ProtocolParameters::mainnet_defaults(),
            100,
            300,
            None,
        )
        .err()
        .unwrap_or_default()
    }

    fn missing_input_witness(errors: &[ValidationError]) -> Vec<String> {
        errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::MissingInputWitness(h) => Some(h.clone()),
                _ => None,
            })
            .collect()
    }

    fn hex28(b: [u8; 28]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn byron_input_covered_by_vkey_witness_whose_hash_is_the_root_is_accepted() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let root = root_of_vkey(&sk.verification_key().to_bytes());
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        tx.witness_set.vkey_witnesses = vec![vkey_witness_for(&sk, &tx.hash)];
        let errors = byron_errors(&utxo_set, &tx);
        assert!(errors.is_empty(), "got {errors:?}");
    }

    #[test]
    fn byron_input_with_vkey_witness_for_a_different_key_is_rejected() {
        let owner = dugite_crypto::keys::PaymentSigningKey::generate();
        let other = dugite_crypto::keys::PaymentSigningKey::generate();
        let root = root_of_vkey(&owner.verification_key().to_bytes());
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        tx.witness_set.vkey_witnesses = vec![vkey_witness_for(&other, &tx.hash)];
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(
            missing_input_witness(&errors),
            vec![hex28(root)],
            "got {errors:?}"
        );
    }

    /// The vkey witness covers the root by `blake2b_224(vkey)` ONLY. The root a
    /// bootstrap witness would rebuild from the same key (sha3-256 over the
    /// address preimage) is a DIFFERENT hash and must not be accepted when it
    /// arrives as a plain vkey witness.
    #[test]
    fn byron_input_with_root_of_bootstrap_derivation_is_not_covered_by_a_vkey_witness() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let vk = sk.verification_key().to_bytes();
        let mut xpub = vk.to_vec();
        xpub.extend_from_slice(&[0x07u8; 32]);
        let bootstrap_root = super::compute_bootstrap_root(&xpub, &[0xa0]).unwrap();
        assert_ne!(bootstrap_root, root_of_vkey(&vk), "test setup");
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&bootstrap_root);
        tx.witness_set.vkey_witnesses = vec![vkey_witness_for(&sk, &tx.hash)];
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(
            missing_input_witness(&errors),
            vec![hex28(bootstrap_root)],
            "got {errors:?}"
        );
    }

    #[test]
    fn byron_input_covered_by_matching_bootstrap_witness_is_still_accepted() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let vk = sk.verification_key().to_bytes();
        let mut xpub = vk.to_vec();
        xpub.extend_from_slice(&[0x07u8; 32]);
        let root = super::compute_bootstrap_root(&xpub, &[0xa0]).unwrap();
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        tx.witness_set.bootstrap_witnesses.push(BootstrapWitness {
            vkey: vk.to_vec(),
            signature: sk.sign(tx.hash.as_bytes()),
            chain_code: vec![0x07u8; 32],
            attributes: vec![0xa0],
        });
        let errors = byron_errors(&utxo_set, &tx);
        assert!(errors.is_empty(), "got {errors:?}");
    }

    #[test]
    fn byron_input_with_no_witness_at_all_is_rejected() {
        let root = [0x5Au8; 28];
        let (utxo_set, tx, _) = make_byron_utxo_tx_with_root(&root);
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(
            missing_input_witness(&errors),
            vec![hex28(root)],
            "got {errors:?}"
        );
    }

    /// Coverage is a SET: a matching hash with a bad signature is not a missing
    /// witness, it is `InvalidWitnessSignature` (`validateVerifiedWits` is a
    /// separate predicate).
    #[test]
    fn byron_input_vkey_witness_with_invalid_signature_fails_the_signature_check() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let root = root_of_vkey(&sk.verification_key().to_bytes());
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        let mut w = vkey_witness_for(&sk, &tx.hash);
        w.signature[0] ^= 0x01;
        tx.witness_set.vkey_witnesses = vec![w];
        let errors = byron_errors(&utxo_set, &tx);
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InvalidWitnessSignature(_)
                    | ValidationError::InvalidWitnessKey { .. }
            )),
            "got {errors:?}"
        );
        assert!(missing_input_witness(&errors).is_empty(), "got {errors:?}");
    }

    /// A malformed (non-32-byte) vkey must never cover a root, even if its hash
    /// equals the root.
    #[test]
    fn byron_input_is_not_covered_by_a_malformed_vkey_witness() {
        let short = vec![0x11u8; 31];
        let root = root_of_vkey(&short);
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        tx.witness_set.vkey_witnesses = vec![VKeyWitness {
            vkey: short,
            signature: vec![0u8; 64],
        }];
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(missing_input_witness(&errors).len(), 1, "got {errors:?}");
    }

    #[test]
    fn byron_collateral_needs_the_same_witness_as_a_byron_input() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let covered_root = root_of_vkey(&sk.verification_key().to_bytes());
        let uncovered_root = [0x6Bu8; 28];
        let (mut utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&covered_root);
        let collateral = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            collateral.clone(),
            TransactionOutput {
                address: Address::Byron(dugite_primitives::address::ByronAddress {
                    payload: synth_byron_addr_with_root(&uncovered_root),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.body.collateral = vec![collateral];
        tx.witness_set.vkey_witnesses = vec![vkey_witness_for(&sk, &tx.hash)];
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(
            missing_input_witness(&errors),
            vec![hex28(uncovered_root)],
            "got {errors:?}"
        );
    }

    #[test]
    fn two_inputs_with_one_uncovered_root_report_it_once() {
        let root = [0x7Cu8; 28];
        let (mut utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        let second = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC2u8; 32]),
            index: 1,
        };
        utxo_set.insert(
            second.clone(),
            TransactionOutput {
                address: Address::Byron(dugite_primitives::address::ByronAddress {
                    payload: synth_byron_addr_with_root(&root),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.body.inputs.push(second);
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(missing_input_witness(&errors).len(), 1, "got {errors:?}");
    }

    // -----------------------------------------------------------------------
    // Tests — a BOOTSTRAP witness satisfies a Shelley key-hash requirement
    //
    // `witsKeyHashes = keyHashWitnessesTxWits` (Shelley/Rules/Utxow.hs L295;
    // Alonzo Utxow L321/L351; Babbage L338/L369) is the union of
    // `witVKeyHash` and `bootstrapWitKeyHash`, and `validateNeededWitnesses`
    // checks EVERY needed key hash against it, not only Byron roots. Each test
    // uses a credential whose 28 bytes equal the bootstrap witness's rebuilt
    // root, with a no-witness control that must fail first.
    // -----------------------------------------------------------------------

    fn bootstrap_witness_and_root(
        sk: &dugite_crypto::keys::PaymentSigningKey,
        tx_hash: &Hash32,
    ) -> (BootstrapWitness, [u8; 28]) {
        let vk = sk.verification_key().to_bytes();
        let mut xpub = vk.to_vec();
        xpub.extend_from_slice(&[0x07u8; 32]);
        let root = super::compute_bootstrap_root(&xpub, &[0xa0]).unwrap();
        (
            BootstrapWitness {
                vkey: vk.to_vec(),
                signature: sk.sign(tx_hash.as_bytes()),
                chain_code: vec![0x07u8; 32],
                attributes: vec![0xa0],
            },
            root,
        )
    }

    fn certificate_witness_errors(errors: &[ValidationError]) -> usize {
        errors
            .iter()
            .filter(|e| matches!(e, ValidationError::MissingCertificateWitness(_)))
            .count()
    }

    #[test]
    fn bootstrap_witness_covers_a_shelley_key_hash_input() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let (_, mut tx, input) = make_byron_utxo_tx_with_root(&[0u8; 28]);
        let (bw, root) = bootstrap_witness_and_root(&sk, &tx.hash);
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input,
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::VerificationKey(Hash28::from_bytes(root)),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let control = byron_errors(&utxo_set, &tx);
        assert_eq!(
            missing_input_witness(&control),
            vec![hex28(root)],
            "control {control:?}"
        );
        tx.witness_set.bootstrap_witnesses.push(bw);
        let errors = byron_errors(&utxo_set, &tx);
        assert!(errors.is_empty(), "got {errors:?}");
    }

    #[test]
    fn bootstrap_witness_covers_a_required_signer() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let (_, tx0, _) = make_byron_utxo_tx_with_root(&[0u8; 28]);
        let (bw, root) = bootstrap_witness_and_root(&sk, &tx0.hash);
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        tx.body.required_signers = vec![Hash28::from_bytes(root).to_hash32_padded()];
        // Control: the Byron input is covered, only the required signer is not.
        let control = byron_errors(&utxo_set, &tx);
        assert!(
            control
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRequiredSigner(_))),
            "control {control:?}"
        );
        tx.witness_set.bootstrap_witnesses.push(bw);
        let errors = byron_errors(&utxo_set, &tx);
        assert!(errors.is_empty(), "got {errors:?}");
    }

    #[test]
    fn bootstrap_witness_covers_a_certificate_credential() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let (_, tx0, _) = make_byron_utxo_tx_with_root(&[0u8; 28]);
        let (bw, root) = bootstrap_witness_and_root(&sk, &tx0.hash);
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        tx.body.certificates = vec![Certificate::StakeDeregistration(
            Credential::VerificationKey(Hash28::from_bytes(root)),
        )];
        let control = byron_errors(&utxo_set, &tx);
        assert_eq!(
            certificate_witness_errors(&control),
            1,
            "control {control:?}"
        );
        tx.witness_set.bootstrap_witnesses.push(bw);
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(certificate_witness_errors(&errors), 0, "got {errors:?}");
    }

    #[test]
    fn bootstrap_witness_covers_a_withdrawal_credential() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let (_, tx0, _) = make_byron_utxo_tx_with_root(&[0u8; 28]);
        let (bw, root) = bootstrap_witness_and_root(&sk, &tx0.hash);
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        let mut account = vec![0xe1u8]; // reward address, key hash, mainnet
        account.extend_from_slice(&root);
        tx.body.withdrawals.insert(account, Lovelace(0));
        let withdrawal_errors = |errors: &[ValidationError]| {
            errors
                .iter()
                .filter(|e| matches!(e, ValidationError::MissingWithdrawalWitness(_)))
                .count()
        };
        let control = byron_errors(&utxo_set, &tx);
        assert_eq!(withdrawal_errors(&control), 1, "control {control:?}");
        tx.witness_set.bootstrap_witnesses.push(bw);
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(withdrawal_errors(&errors), 0, "got {errors:?}");
    }

    #[test]
    fn bootstrap_witness_covers_a_voter_credential() {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let (_, tx0, _) = make_byron_utxo_tx_with_root(&[0u8; 28]);
        let (bw, root) = bootstrap_witness_and_root(&sk, &tx0.hash);
        let (utxo_set, mut tx, _) = make_byron_utxo_tx_with_root(&root);
        // A voter with no votes cast: only the voter's witness requirement is
        // under test (the check reports it as MissingCertificateWitness).
        tx.body.voting_procedures.insert(
            dugite_primitives::transaction::Voter::DRep(Credential::VerificationKey(
                Hash28::from_bytes(root),
            )),
            BTreeMap::new(),
        );
        let control = byron_errors(&utxo_set, &tx);
        assert_eq!(
            certificate_witness_errors(&control),
            1,
            "control {control:?}"
        );
        tx.witness_set.bootstrap_witnesses.push(bw);
        let errors = byron_errors(&utxo_set, &tx);
        assert_eq!(certificate_witness_errors(&errors), 0, "got {errors:?}");
    }

    // -----------------------------------------------------------------------
    // Tests — F2: ConwayDRepNotRegistered (#546 security audit)
    //
    // `UnregDRep` for a non-existent DRep must be rejected to prevent
    // fabricating an ADA-refund without a corresponding deposit.
    // -----------------------------------------------------------------------

    fn make_unreg_drep_tx(cred_hash: Hash28) -> (UtxoSet, Transaction) {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.certificates.push(Certificate::UnregDRep {
            credential: Credential::VerificationKey(cred_hash),
            refund: Lovelace(2_000_000),
        });
        (utxo_set, tx)
    }

    /// `UnregDRep` for a non-registered DRep → `DRepNotRegistered` when `registered_dreps` provided.
    #[test]
    fn test_unreg_drep_not_registered_rejected() {
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, tx) = make_unreg_drep_tx(cred_hash);
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9; // Conway
            p
        };
        let registered_dreps: std::collections::HashSet<Hash32> = std::collections::HashSet::new(); // empty — DRep not registered
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepNotRegistered { .. })),
            "expected DRepNotRegistered for unregistered DRep, got {errors:?}"
        );
    }

    /// `UnregDRep` for a registered DRep → no `DRepNotRegistered`.
    #[test]
    fn test_unreg_drep_registered_accepted() {
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, tx) = make_unreg_drep_tx(cred_hash);
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        // Build registered_dreps with the typed hash for this credential
        let credential = Credential::VerificationKey(cred_hash);
        let key = credential.to_typed_hash32();
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(key);

        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .err()
        .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepNotRegistered { .. })),
            "DRep IS registered — must not produce DRepNotRegistered, got {errors:?}"
        );
    }

    /// `UnregDRep` with no `registered_dreps` provided (mempool mode) → check skipped.
    #[test]
    fn test_unreg_drep_no_registry_check_skipped() {
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, tx) = make_unreg_drep_tx(cred_hash);
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        // registered_dreps=None → check is skipped
        let errors = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None,
            None, // registered_dreps = None
            None, None, None, None, None, None, None,
        )
        .err()
        .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepNotRegistered { .. })),
            "With registered_dreps=None the check must be skipped, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — ConwayDRepIncorrectRefund (P2 follow-up)
    //
    // `UnregDRep` whose declared `refund` does not match the deposit stored
    // at registration time must be rejected. Mirrors Haskell
    // `conwayGovCertTransition` (GOVCERT). The check runs in
    // `validate_transaction_with_context` (drep_deposits lives on the
    // ValidationContext).
    // -----------------------------------------------------------------------

    /// Refund matches stored deposit → no DRepIncorrectRefund.
    #[test]
    fn test_unreg_drep_refund_matches_accepted() {
        use crate::validation::{validate_transaction_with_context, ValidationContext};
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, mut tx, _) = make_valid_tx();
        let stored_deposit = 500_000_000u64;
        tx.body.certificates.push(Certificate::UnregDRep {
            credential: Credential::VerificationKey(cred_hash),
            refund: Lovelace(stored_deposit), // matches stored
        });
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        let credential = Credential::VerificationKey(cred_hash);
        let key = credential.to_typed_hash32();
        let mut dreps = std::collections::HashSet::new();
        dreps.insert(key);
        let mut deposits = std::collections::HashMap::new();
        deposits.insert(key, stored_deposit);

        let context = ValidationContext::new()
            .with_dreps(dreps)
            .with_drep_deposits(deposits);

        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context)
                .err()
                .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepIncorrectRefund { .. })),
            "matching refund must not produce DRepIncorrectRefund, got {errors:?}"
        );
    }

    /// Refund != stored deposit → DRepIncorrectRefund fires.
    #[test]
    fn test_unreg_drep_refund_mismatch_rejected() {
        use crate::validation::{validate_transaction_with_context, ValidationContext};
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, mut tx, _) = make_valid_tx();
        let stored_deposit = 500_000_000u64;
        let declared_refund = 999_999_999u64; // mismatch
        tx.body.certificates.push(Certificate::UnregDRep {
            credential: Credential::VerificationKey(cred_hash),
            refund: Lovelace(declared_refund),
        });
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        let credential = Credential::VerificationKey(cred_hash);
        let key = credential.to_typed_hash32();
        let mut dreps = std::collections::HashSet::new();
        dreps.insert(key);
        let mut deposits = std::collections::HashMap::new();
        deposits.insert(key, stored_deposit);

        let context = ValidationContext::new()
            .with_dreps(dreps)
            .with_drep_deposits(deposits);

        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context)
                .unwrap_err();

        let found = errors.iter().any(|e| {
            matches!(
                e,
                ValidationError::DRepIncorrectRefund {
                    declared,
                    expected,
                    ..
                }
                if *declared == declared_refund && *expected == stored_deposit
            )
        });
        assert!(
            found,
            "refund mismatch must produce DRepIncorrectRefund(declared={declared_refund}, \
             expected={stored_deposit}), got {errors:?}"
        );
    }

    /// `drep_deposits=None` → refund check skipped (lenient default).
    #[test]
    fn test_unreg_drep_refund_no_deposits_skipped() {
        use crate::validation::{validate_transaction_with_context, ValidationContext};
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.certificates.push(Certificate::UnregDRep {
            credential: Credential::VerificationKey(cred_hash),
            refund: Lovelace(999_999_999), // would mismatch if checked
        });
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        let credential = Credential::VerificationKey(cred_hash);
        let key = credential.to_typed_hash32();
        let mut dreps = std::collections::HashSet::new();
        dreps.insert(key);

        // drep_deposits NOT supplied → predicate must be silently skipped
        let context = ValidationContext::new().with_dreps(dreps);

        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context)
                .err()
                .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepIncorrectRefund { .. })),
            "drep_deposits=None must skip refund check, got {errors:?}"
        );
    }

    /// Unknown DRep + refund mismatch → only DRepNotRegistered fires
    /// (mirrors Haskell `?!` short-circuit before the refund check).
    #[test]
    fn test_unreg_drep_unknown_skips_refund_check() {
        use crate::validation::{validate_transaction_with_context, ValidationContext};
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.certificates.push(Certificate::UnregDRep {
            credential: Credential::VerificationKey(cred_hash),
            refund: Lovelace(999_999_999),
        });
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        // DRep is NOT in registered_dreps; refund check should be skipped
        // (DRepNotRegistered handles it).
        let credential = Credential::VerificationKey(cred_hash);
        let key = credential.to_typed_hash32();
        let mut deposits = std::collections::HashMap::new();
        deposits.insert(key, 500_000_000u64);

        let context = ValidationContext::new()
            .with_dreps(std::collections::HashSet::new()) // empty
            .with_drep_deposits(deposits);

        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context)
                .unwrap_err();

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepNotRegistered { .. })),
            "expected DRepNotRegistered for unknown DRep, got {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepIncorrectRefund { .. })),
            "unknown DRep must short-circuit refund check, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — POOL.3 lower bound (StakePoolRetirementWrongEpochPOOL)
    //
    // Mirrors Haskell `cEpoch < e && e <= limitEpoch` — retirement epoch
    // must be STRICTLY in the future, and not exceed `cEpoch + eMax`.
    // -----------------------------------------------------------------------

    /// Retirement epoch <= current_epoch → PoolRetirementTooEarly fires.
    #[test]
    fn test_pool_retirement_too_early_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: Hash28::from_bytes([0xAB; 28]),
            epoch: 100, // == current_epoch → fails strict lower bound
        });
        let params = ProtocolParameters::mainnet_defaults();
        // current_epoch=100 supplied via validate_transaction_with_pools
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            Some(100),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .err()
        .unwrap_or_default();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::PoolRetirementTooEarly { .. })),
            "retirement_epoch == current_epoch must produce PoolRetirementTooEarly, got {errors:?}"
        );
    }

    /// Retirement epoch > current_epoch and <= current_epoch + eMax → accepted.
    #[test]
    fn test_pool_retirement_valid_window_accepted() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: Hash28::from_bytes([0xAB; 28]),
            epoch: 110, // strictly > current_epoch, within e_max
        });
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            Some(100),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .err()
        .unwrap_or_default();
        assert!(
            !errors.iter().any(|e| matches!(
                e,
                ValidationError::PoolRetirementTooEarly { .. }
                    | ValidationError::PoolRetirementTooLate { .. }
            )),
            "valid retirement window must not produce PoolRetirementTooEarly/Late, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — Allegra+ InvalidMetadata (64-byte leaf limit)
    // -----------------------------------------------------------------------

    fn make_tx_with_metadata_text(text: String) -> (UtxoSet, Transaction) {
        use dugite_primitives::transaction::{AuxiliaryData, TransactionMetadatum};
        let (utxo_set, mut tx, _) = make_valid_tx();
        let mut meta = ::std::collections::BTreeMap::new();
        meta.insert(0u64, TransactionMetadatum::Text(text));
        let aux = AuxiliaryData {
            metadata: meta,
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        };
        // Add the aux_data_hash so the hash-presence predicate doesn't
        // fire ahead of InvalidMetadata.
        tx.body.auxiliary_data_hash = Some(Hash32::ZERO);
        tx.auxiliary_data = Some(aux);
        (utxo_set, tx)
    }

    /// Metadata text leaf > 64 bytes at Allegra+ → InvalidMetadata fires.
    #[test]
    fn test_invalid_metadata_oversize_text_rejected() {
        let oversized = "a".repeat(65);
        let (utxo_set, tx) = make_tx_with_metadata_text(oversized);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidMetadata { .. })),
            "65-byte metadata text must produce InvalidMetadata, got {errors:?}"
        );
    }

    /// Metadata text leaf == 64 bytes at Allegra+ → accepted.
    #[test]
    fn test_invalid_metadata_64_byte_text_accepted() {
        let exact = "a".repeat(64);
        let (utxo_set, tx) = make_tx_with_metadata_text(exact);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidMetadata { .. })),
            "64-byte metadata text must NOT produce InvalidMetadata, got {errors:?}"
        );
    }

    /// At PV<3 (Shelley) the check is skipped (Haskell pre-Allegra
    /// decoder version <= 2 didn't enforce the cap).
    #[test]
    fn test_invalid_metadata_skipped_at_shelley() {
        let oversized = "a".repeat(100);
        let (utxo_set, tx) = make_tx_with_metadata_text(oversized);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 2; // Shelley
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidMetadata { .. })),
            "Pre-Allegra (PV=2) must skip InvalidMetadata, got {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests — MalformedScriptWitnesses / MalformedReferenceScripts (Babbage+)
    //
    // Witness-set and tx-output reference scripts must pass `validScript pv`
    // — Plutus scripts must decode as flat UPLC AND their language version
    // must be supported at the current PV.
    // -----------------------------------------------------------------------

    fn minimal_plutus_program_flat() -> Vec<u8> {
        let p = dugite_uplc::program::Program {
            version: dugite_uplc::program::Program::version_triple(1, 0, 0),
            term: dugite_uplc::term::Term::Const(dugite_uplc::term::Constant::Integer(0.into())),
        };
        p.to_flat().expect("flat-encode minimal Plutus program")
    }

    /// CBOR-wrapped form of [`minimal_plutus_program_flat`] — the format
    /// real on-chain Plutus WITNESS scripts use. The witness-set array
    /// element (`[* bytes]`), once unwrapped off the wire, is itself a
    /// CBOR bytestring wrapping the flat program (`Program::from_cbor`
    /// requires this — issue #792). `ScriptRef` (reference scripts) does
    /// NOT carry this extra wrapper (`dugite-serialization`'s
    /// `read_script_ref` already strips it), so
    /// [`minimal_plutus_program_flat`] remains the correct fixture for
    /// `ScriptRef` tests.
    fn minimal_plutus_program_cbor() -> Vec<u8> {
        let p = dugite_uplc::program::Program {
            version: dugite_uplc::program::Program::version_triple(1, 0, 0),
            term: dugite_uplc::term::Term::Const(dugite_uplc::term::Constant::Integer(0.into())),
        };
        p.to_cbor().expect("cbor-encode minimal Plutus program")
    }

    /// Garbage bytes in `witness_set.plutus_v1_scripts` → MalformedScriptWitnesses.
    #[test]
    fn test_malformed_plutus_v1_witness_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set
            .plutus_v1_scripts
            .push(vec![0xff, 0xee, 0xdd]);
        let params = ProtocolParameters::mainnet_defaults();
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
            "garbage Plutus V1 witness must produce MalformedScriptWitnesses, got {errors:?}"
        );
    }

    /// Era gate: `MalformedScriptWitnesses` is a Babbage+ (PV>=7) predicate and
    /// does NOT exist in the Alonzo UTXOW rule. The same garbage V1 witness that
    /// is rejected at PV7 must NOT be flagged at PV6 (Alonzo) — mainnet tx
    /// 61073ad8… class, where a well-formed-on-chain V1 script was wrongly
    /// rejected during Alonzo sync.
    #[test]
    fn test_malformed_script_witnesses_gated_to_babbage() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set
            .plutus_v1_scripts
            .push(vec![0xff, 0xee, 0xdd]);

        let mut alonzo = ProtocolParameters::mainnet_defaults();
        alonzo.protocol_version_major = 6; // Alonzo
        let alonzo_errors = validate_transaction(&tx, &utxo_set, &alonzo, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !alonzo_errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
            "Alonzo (PV6) must NOT run the Babbage-only MalformedScriptWitnesses check, got {alonzo_errors:?}"
        );

        let mut babbage = ProtocolParameters::mainnet_defaults();
        babbage.protocol_version_major = 7; // Babbage
        let babbage_errors = validate_transaction(&tx, &utxo_set, &babbage, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            babbage_errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
            "Babbage (PV7) must run the check and reject the garbage V1 witness, got {babbage_errors:?}"
        );
    }

    /// A zero-amount withdrawal must NOT be rejected in ANY era — cardano-ledger
    /// has no `wdrlNotZero` predicate; the only rule is amount==balance
    /// (`isSubmapOfUM`), which accepts `0 == 0`. Mainnet Alonzo tx fc7ca745…
    /// carried a 0-lovelace withdrawal and was accepted on-chain.
    #[test]
    fn test_zero_amount_withdrawal_accepted_all_eras() {
        let mut reward_account = vec![0xe1u8]; // mainnet VKey-staking reward account
        reward_account.extend_from_slice(&[0x09u8; 28]);
        for pv in [2u64, 5, 6, 7, 9] {
            let (utxo_set, mut tx, _) = make_valid_tx();
            tx.body.withdrawals.insert(
                reward_account.clone(),
                dugite_primitives::value::Lovelace(0),
            );
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .err()
                .unwrap_or_default();
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::ZeroWithdrawal { .. })),
                "PV{pv}: a zero-amount withdrawal must not produce ZeroWithdrawal; got {errors:?}"
            );
        }
    }

    /// Real CBOR-wrapped-flat Plutus V1 witness bytes at PV >= 5 → no
    /// MalformedScriptWitnesses. Witness scripts require the CBOR
    /// bytestring wrapper (issue #792) — `minimal_plutus_program_cbor`
    /// supplies it.
    #[test]
    fn test_well_formed_plutus_v1_witness_accepted() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set
            .plutus_v1_scripts
            .push(minimal_plutus_program_cbor());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
            "well-formed Plutus V1 witness must not produce MalformedScriptWitnesses, got {errors:?}"
        );
    }

    /// Issue #792: a raw-flat (unwrapped) witness script — i.e. the exact
    /// bytes `minimal_plutus_program_flat` produces, WITHOUT the mandatory
    /// CBOR bytestring wrapper — must now be rejected as
    /// MalformedScriptWitnesses. Haskell's `deserialiseScript` requires
    /// `CBOR.decodeBytes` to succeed before flat-decoding; skipping the
    /// wrapper is a hard decode error for every Plutus language.
    #[test]
    fn test_raw_flat_witness_without_cbor_wrapper_rejected() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        tx.witness_set
            .plutus_v1_scripts
            .push(minimal_plutus_program_flat());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
            "raw-flat (unwrapped) witness script must produce MalformedScriptWitnesses, got {errors:?}"
        );
    }

    /// PlutusV3 script at PV < 9 → MalformedScriptWitnesses (language not yet supported).
    #[test]
    fn test_plutus_v3_witness_rejected_before_pv9() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Even a well-formed V3 script is malformed at PV < 9 because the language
        // is not yet enabled — matches `isValidPlutusScript (pvMajor pv)`.
        tx.witness_set
            .plutus_v3_scripts
            .push(minimal_plutus_program_flat());
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage — V3 not yet allowed
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedScriptWitnesses { .. })),
            "Plutus V3 witness at PV=8 must produce MalformedScriptWitnesses, got {errors:?}"
        );
    }

    /// Garbage bytes in `output.script_ref::PlutusV2` → MalformedReferenceScripts.
    #[test]
    fn test_malformed_reference_script_rejected() {
        use dugite_primitives::transaction::ScriptRef;
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Attach a garbage Plutus V2 reference script to an output PRODUCED
        // by this tx.
        tx.body.outputs[0].script_ref = Some(ScriptRef::PlutusV2(vec![0xff, 0xee]));
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // V2 supported
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedReferenceScripts { .. })),
            "garbage ref script must produce MalformedReferenceScripts, got {errors:?}"
        );
    }

    /// Well-formed ref script at supported PV → no MalformedReferenceScripts.
    #[test]
    fn test_well_formed_reference_script_accepted() {
        use dugite_primitives::transaction::ScriptRef;
        let (utxo_set, mut tx, _) = make_valid_tx();
        // Real on-chain reference scripts are CBOR-bytestring-wrapped flat
        // (cbor(flat)), exactly like witness scripts — NOT raw flat. #792's
        // ref-script decode check therefore requires `from_cbor` (corrected
        // after the #836 tx6.json fixture proved the double-wrap); build the
        // fixture to match real chain data.
        tx.body.outputs[0].script_ref = Some(ScriptRef::PlutusV2(minimal_plutus_program_cbor()));
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::MalformedReferenceScripts { .. })),
            "well-formed ref script must not produce MalformedReferenceScripts, got {errors:?}"
        );
    }

    /// `RegDRep` for an already-registered DRep must not produce `DRepNotRegistered`.
    /// (Regression: ensure the check only applies to `UnregDRep`.)
    #[test]
    fn test_reg_drep_not_affected_by_unreg_check() {
        let (utxo_set, mut tx, _) = make_valid_tx();
        let cred_hash = Hash28::from_bytes([0xDEu8; 28]);
        tx.body.certificates.push(Certificate::RegDRep {
            credential: Credential::VerificationKey(cred_hash),
            deposit: dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults()
                .drep_deposit,
            anchor: None,
        });
        let params = {
            let mut p = ProtocolParameters::mainnet_defaults();
            p.protocol_version_major = 9;
            p
        };
        let registered_dreps: std::collections::HashSet<Hash32> = std::collections::HashSet::new();
        let errors = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .err()
        .unwrap_or_default();
        // RegDRep must never produce DRepNotRegistered (that's for UnregDRep only)
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepNotRegistered { .. })),
            "RegDRep must not produce DRepNotRegistered, got {errors:?}"
        );
    }

    /// A thread that has the large-decode permit checks the witnesses' signatures itself; any
    /// other thread hands them to the pool. A validation holds the permit for a whole
    /// judgement, and the pool's workers may all be waiting for that permit: the validating
    /// thread must not wait for them. Same result either way.
    #[cfg(feature = "parallel-verification")]
    #[test]
    fn signatures_are_checked_on_the_calling_thread_while_it_has_the_large_decode_permit() {
        use super::{verify_witness_signatures, HasWitnessFields};
        use std::sync::Mutex;
        use std::thread::ThreadId;

        /// A witness that notes which thread asked for its key. Its key has no valid size, so
        /// every one of them is an error.
        struct Seen<'a>(&'a Mutex<Vec<ThreadId>>);
        impl HasWitnessFields for Seen<'_> {
            fn vkey(&self) -> &[u8] {
                self.0.lock().unwrap().push(std::thread::current().id());
                &[]
            }
            fn signature(&self) -> &[u8] {
                &[]
            }
        }
        let check = || {
            let threads = Mutex::new(Vec::new());
            let witnesses: Vec<Seen<'_>> = (0..64).map(|_| Seen(&threads)).collect();
            let errors = verify_witness_signatures(&witnesses, &[0u8; 32]);
            drop(witnesses);
            (errors.len(), threads.into_inner().unwrap())
        };
        // On a thread of its own: not a worker of the pool, and no other test's permit.
        std::thread::spawn(move || {
            let me = std::thread::current().id();

            let (errors, threads) = check();
            assert_eq!(errors, 64);
            assert_eq!(threads.len(), 64);
            assert!(
                threads.iter().all(|t| *t != me),
                "without the permit the pool checks them"
            );

            // Other tests of this process take the permit for a moment each.
            let reserved = loop {
                if let Some(reserved) = dugite_uplc::big_decode::try_reserve() {
                    break reserved;
                }
                dugite_uplc::big_decode::wait_until_free();
            };
            let (errors, threads) = check();
            assert_eq!(errors, 64, "the same result");
            assert_eq!(threads.len(), 64);
            assert!(
                threads.iter().all(|t| *t == me),
                "with the permit this thread checks them itself"
            );
            drop(reserved);

            let (_, threads) = check();
            assert!(
                threads.iter().all(|t| *t != me),
                "and the pool again after it"
            );
        })
        .join()
        .unwrap();
    }
}
