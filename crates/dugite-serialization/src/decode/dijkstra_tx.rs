//! The transaction of the Dijkstra era, as cardano-node 12.0.1 reads it.
//!
//! ```text
//! transaction      = [transaction_body, witness_set, auxiliary_data / nil]
//!                  / [transaction_body, witness_set, true, auxiliary_data / nil]
//! sub_transaction  = [sub_transaction_body, witness_set, auxiliary_data / nil]
//! ```
//!
//! That is the form of the mempool and of the submission; a block has its own
//! (`super::era_dijkstra`). Sources, all of cardano-ledger 12.0.1: `Dijkstra/TxBody.hs:340-483`
//! (body), `Dijkstra/Tx.hs` (transaction), `Dijkstra/TxCert.hs:236-250` (certificates),
//! `Dijkstra/Scripts.hs` (balance intervals).
//!
//! One reader serves both levels, as `decoderByKey` does. The witness set, the auxiliary data,
//! the outputs, the certificates and the governance fields are read by the decoders shared with
//! Conway, which take the version 12 rules from [`Reader::decoder_version`].

use super::era_conway::{
    decode_auxiliary_data, decode_conway_witness_set, read_conway_certificate, read_mint_map,
    read_plutus_data, read_positive_coin, read_proposal_procedure, read_stake_credential,
    read_transaction_output, read_tx_input, read_voting_procedures, read_withdrawals,
};
use super::helpers::{
    mark_sparse_keyed_body_key, read_hash28, read_hash32, read_lovelace, read_network_id,
    require_body_keys, require_non_empty,
};
use super::raw::KeepRaw;
use super::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    AccountBalanceInterval, AuxiliaryData, PlutusData, SubTransaction, Transaction, TransactionBody,
};
use dugite_primitives::value::Lovelace;
use minicbor::data::Type;
use std::collections::HashSet;

type Res<T> = Result<T, SerializationError>;

fn error(message: impl Into<String>) -> SerializationError {
    SerializationError::CborDecode(message.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Top,
    Sub,
}

/// The body of a top-level transaction.
pub(crate) fn decode_dijkstra_tx_body(r: &mut Reader<'_>) -> Res<TransactionBody> {
    read_body(r, Level::Top)
}

/// The body of a sub-transaction, with an id of zero: the id is the hash of the bytes read.
pub(crate) fn decode_sub_tx_body(r: &mut Reader<'_>) -> Res<SubTransaction> {
    let body = read_body(r, Level::Sub)?;
    Ok(SubTransaction {
        inputs: body.inputs,
        outputs: body.outputs,
        ttl: body.ttl,
        certificates: body.certificates,
        withdrawals: body.withdrawals,
        validity_interval_start: body.validity_interval_start,
        mint: body.mint,
        script_data_hash: body.script_data_hash,
        guards: body.guards,
        network_id: body.network_id,
        reference_inputs: body.reference_inputs,
        voting_procedures: body.voting_procedures,
        proposal_procedures: body.proposal_procedures,
        treasury_value: body.treasury_value,
        donation: body.donation,
        direct_deposits: body.direct_deposits,
        account_balance_intervals: body.account_balance_intervals,
        required_top_level_guards: body.required_top_level_guards,
        auxiliary_data_hash: body.auxiliary_data_hash,
        ..Default::default()
    })
}

/// `DecCBOR (Annotator (DijkstraTxBodyRaw l era))` (`TxBody.hs:340-483`): `decodeSparseKeyed`,
/// so a key may stand once only, and a key that the level does not have is refused.
fn read_body(r: &mut Reader<'_>, level: Level) -> Res<TransactionBody> {
    let (name, required): (_, &[(u8, &str)]) = match level {
        Level::Top => (
            "Annotator (DijkstraTxBodyRaw 'TopTx DijkstraEra)",
            &[(0, "inputs"), (1, "outputs"), (2, "fee")],
        ),
        Level::Sub => (
            "Annotator (DijkstraTxBodyRaw 'SubTx DijkstraEra)",
            &[(0, "inputs"), (1, "outputs")],
        ),
    };
    let top = level == Level::Top;
    let mut b = TransactionBody::default();
    let mut seen_keys = 0;
    r.for_each_map_entry(|r| {
        let key = r.read_uint()?;
        mark_sparse_keyed_body_key(&mut seen_keys, key, name)?;
        match key {
            0 => b.inputs = r.read_set_strict(read_tx_input)?,
            1 => b.outputs = r.read_array(|r| read_transaction_output(r, Era::Dijkstra))?,
            2 if top => b.fee = read_lovelace(r)?,
            3 => b.ttl = Some(SlotNo(r.read_uint()?)),
            4 => {
                b.certificates = r.read_set_strict(read_conway_certificate)?;
                require_non_empty(b.certificates.is_empty(), "Certificates")?;
            }
            5 => {
                b.withdrawals = read_withdrawals(r)?;
                require_non_empty(b.withdrawals.is_empty(), "Withdrawals")?;
            }
            7 => b.auxiliary_data_hash = Some(read_hash32(r)?),
            8 => b.validity_interval_start = Some(SlotNo(r.read_uint()?)),
            9 => {
                b.mint = read_mint_map(r)?;
                require_non_empty(b.mint.is_empty(), "Mint")?;
            }
            11 => b.script_data_hash = Some(read_hash32(r)?),
            13 if top => {
                b.collateral = r.read_set_strict(read_tx_input)?;
                require_non_empty(b.collateral.is_empty(), "Collateral Inputs")?;
            }
            14 => {
                b.guards = read_guards(r)?;
                require_non_empty(b.guards.is_empty(), "Guards")?;
                if top {
                    // The key hashes also stand where the witness checks of every era look.
                    b.required_signers = b
                        .guards
                        .iter()
                        .filter_map(|guard| match guard {
                            Credential::VerificationKey(hash) => Some(hash.to_hash32_padded()),
                            Credential::Script(_) => None,
                        })
                        .collect();
                }
            }
            15 => b.network_id = Some(read_network_id(r)?),
            16 if top => b.collateral_return = Some(read_transaction_output(r, Era::Dijkstra)?),
            17 if top => b.total_collateral = Some(read_lovelace(r)?),
            18 => {
                b.reference_inputs = r.read_set_strict(read_tx_input)?;
                require_non_empty(b.reference_inputs.is_empty(), "Reference Inputs")?;
            }
            19 => {
                b.voting_procedures = read_voting_procedures(r)?;
                require_non_empty(b.voting_procedures.is_empty(), "VotingProcedures")?;
            }
            20 => {
                b.proposal_procedures =
                    r.read_set_strict(|r| read_proposal_procedure(r, Era::Dijkstra))?;
                require_non_empty(b.proposal_procedures.is_empty(), "ProposalProcedures")?;
            }
            21 => b.treasury_value = Some(read_lovelace(r)?),
            22 => b.donation = Some(read_positive_coin(r, "Treasury Donation")?),
            23 if top => b.sub_transactions = decode_sub_transactions(r)?,
            24 => b.required_top_level_guards = read_required_top_level_guards(r)?,
            25 => {
                b.direct_deposits = read_withdrawals(r)?;
                require_non_empty(b.direct_deposits.is_empty(), "DirectDeposits")?;
            }
            26 => {
                b.account_balance_intervals = decode_account_balance_intervals(r)?;
                require_non_empty(
                    b.account_balance_intervals.is_empty(),
                    "AccountBalanceIntervals",
                )?;
            }
            27 if top => {
                b.starting_account_balance_intervals = decode_account_balance_intervals(r)?;
                require_non_empty(
                    b.starting_account_balance_intervals.is_empty(),
                    "StartingAccountBalanceIntervals",
                )?;
            }
            _ => return Err(error(format!("{name}: Unknown field key {key}"))),
        }
        Ok(())
    })?;
    require_body_keys(name, seen_keys, required)?;
    Ok(b)
}

/// `decodeGuards` (`TxBody.hs:1663-1682`).
///
/// The form of the FIRST element holds for the whole set: an array means every element is a
/// credential, anything else means every element is a bare key hash. A mix is refused.
fn read_guards(r: &mut Reader<'_>) -> Res<Vec<Credential>> {
    let mut credentials = None;
    r.read_set_strict(|r| {
        let as_credential = match credentials {
            Some(known) => known,
            None => {
                let first = matches!(r.peek_major()?, Type::Array | Type::ArrayIndef);
                *credentials.insert(first)
            }
        };
        if as_credential {
            read_stake_credential(r)
        } else {
            read_hash28(r).map(Credential::VerificationKey)
        }
        .map_err(|e| error(format!("guards: {e}")))
    })
}

/// `decodeRequiredTopLevelGuards` (`TxBody.hs:470-473`): `decodeNonEmptyMapNoDuplicatesAnn` of a
/// credential to its data or null.
fn read_required_top_level_guards(
    r: &mut Reader<'_>,
) -> Res<Vec<(Credential, Option<PlutusData>)>> {
    let guards = r.read_decode_pairs(read_stake_credential, |r| {
        if r.peek_major()? == Type::Null {
            r.read_null()?;
            return Ok(None);
        }
        read_plutus_data(r).map(Some)
    })?;
    if guards.is_empty() {
        return Err(error(
            "required top-level guards: Got an empty map, expected non-empty",
        ));
    }
    Ok(guards)
}

/// `decodeSubTransactions` (`TxBody.hs` L471-475 of cardano-ledger 12.0.1): an
/// `OMap TxId (Tx SubTx era)`, which is a list of its values, not empty and with no id twice. The
/// set tag may be in front (`decodeNonEmptySetLikeEnforceNoDuplicatesAnn`,
/// `Decoding/Annotated.hs` L252-261).
fn decode_sub_transactions(r: &mut Reader<'_>) -> Res<Vec<SubTransaction>> {
    let mut seen = HashSet::new();
    let subs = r.read_set(|r| {
        let sub = read_sub_transaction(r)?;
        if !seen.insert(sub.tx_id) {
            return Err(error(format!(
                "sub_transactions: duplicate sub-transaction id {} (OMap forbids duplicates)",
                sub.tx_id.to_hex()
            )));
        }
        Ok(sub)
    })?;
    require_non_empty(subs.is_empty(), "SubTransactions")?;
    Ok(subs)
}

/// `decodeRecordNamed "DijkstraSubTx" (const 3)` (`Tx.hs`). The id is the hash of the original
/// bytes of the body alone.
fn read_sub_transaction(r: &mut Reader<'_>) -> Res<SubTransaction> {
    let indef = r.read_record_header("DijkstraSubTx", 3)?;
    let body = KeepRaw::parse_with(r, decode_sub_tx_body)?;
    let witnesses = KeepRaw::parse_with(r, |r| decode_conway_witness_set(r, Era::Dijkstra))?;
    let auxiliary_data = read_nullable_auxiliary_data(r)?;
    r.close_record(indef)?;
    Ok(SubTransaction {
        tx_id: blake2b_256(body.raw),
        raw_body_cbor: Some(body.raw.to_vec()),
        raw_witness_cbor: Some(witnesses.raw.to_vec()),
        witness_set: witnesses.value,
        auxiliary_data,
        ..body.value
    })
}

fn read_nullable_auxiliary_data(r: &mut Reader<'_>) -> Res<Option<AuxiliaryData>> {
    if r.peek_major()? == Type::Null {
        r.read_null()?;
        return Ok(None);
    }
    decode_auxiliary_data(r, Era::Dijkstra).map(Some)
}

/// `Map AccountAddress (AccountBalanceInterval era)`: the same key reader as `Withdrawals`, and
/// a repeated key is refused.
pub(crate) fn decode_account_balance_intervals(
    r: &mut Reader<'_>,
) -> Res<Vec<(Vec<u8>, AccountBalanceInterval)>> {
    r.read_decode_pairs(|r| r.read_reward_account(), decode_account_balance_interval)
}

/// `DecCBOR (AccountBalanceInterval era)`: an unsigned integer is the exact balance; anything
/// else is `[lower / nil, upper / nil]`, not both null.
pub(crate) fn decode_account_balance_interval(r: &mut Reader<'_>) -> Res<AccountBalanceInterval> {
    if matches!(
        r.peek_major()?,
        Type::U8 | Type::U16 | Type::U32 | Type::U64
    ) {
        return Ok(AccountBalanceInterval::exactly(Lovelace(r.read_uint()?)));
    }
    let bound = |r: &mut Reader<'_>| -> Res<Option<Lovelace>> {
        if r.peek_major()? == Type::Null {
            r.read_null()?;
            return Ok(None);
        }
        Ok(Some(Lovelace(r.read_uint()?)))
    };
    let indef = r.read_record_header("AccountBalanceInterval", 2)?;
    let lower = bound(r)?;
    let upper = bound(r)?;
    r.close_record(indef)?;
    if lower.is_none() && upper.is_none() {
        return Err(error("AccountBalanceInterval: both bounds cannot be nil"));
    }
    Ok(AccountBalanceInterval {
        lower,
        upper,
        exact: None,
    })
}

/// Decode a transaction as it is submitted and relayed: `decodeDijkstraTopTx` (`Tx.hs`).
///
/// There is no validity flag of its own: a transaction is submitted as valid. The older form of
/// four elements is taken too, with `true` and nothing else.
pub(crate) fn decode_dijkstra_tx_standalone(cbor: &[u8]) -> Res<Transaction> {
    let tx = decode_dijkstra_tx_any_form(cbor)?;
    if !tx.is_valid {
        return Err(error(
            "Dijkstra tx: value `false` not allowed for `isPhase2Valid`",
        ));
    }
    Ok(tx)
}

/// Decode the submitted form, or `[body, witness_set, is_valid, auxiliary_data / nil]`: what
/// `Transaction::raw_cbor` holds for a transaction that came in a block.
pub(crate) fn decode_dijkstra_tx_any_form(cbor: &[u8]) -> Res<Transaction> {
    let mut r = Reader::for_era(cbor, Era::Dijkstra);
    let r = &mut r;
    let len = r.read_array_header()?;
    if !matches!(len, Some(3 | 4) | None) {
        return Err(error(format!(
            "Dijkstra tx: expected array(3), got {len:?}"
        )));
    }
    let body = KeepRaw::parse_with(r, decode_dijkstra_tx_body)?;
    let witnesses = KeepRaw::parse_with(r, |r| decode_conway_witness_set(r, Era::Dijkstra))?;
    let flag_supplied = r.peek_major()? == Type::Bool;
    let is_valid = if flag_supplied { r.read_bool()? } else { true };
    let auxiliary_data = read_nullable_auxiliary_data(r)?;
    r.close_sum_record(len, if flag_supplied { 4 } else { 3 })?;
    // The payload of a GenTx: `unwrapCBORinCBOR` refuses leftover bytes.
    r.expect_full("transaction")?;
    Ok(Transaction {
        hash: blake2b_256(body.raw),
        era: Era::Dijkstra,
        is_valid,
        auxiliary_data,
        raw_cbor: Some(cbor.to_vec()),
        raw_body_cbor: Some(body.raw.to_vec()),
        raw_witness_cbor: Some(witnesses.raw.to_vec()),
        body: body.value,
        witness_set: witnesses.value,
    })
}
