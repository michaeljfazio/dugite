//! Guards (body key 14) and the guards a level requires of the top level (key 24): what UTXOW and
//! SUBUTXOW ask of them besides the rules for any script (`Rules/Utxow.hs:322-333`).

use std::collections::HashSet;

use dugite_primitives::credentials::Credential;
use dugite_primitives::transaction::{PlutusData, Transaction};

use super::batch::Provided;
use crate::utxo::UtxoLookup;
use crate::validation::ValidationError;

type Required = [(Credential, Option<PlutusData>)];

fn name(guard: &Credential) -> String {
    match guard {
        Credential::VerificationKey(hash) => format!("key {}", hash.to_hex()),
        Credential::Script(hash) => format!("script {}", hash.to_hex()),
    }
}

fn fail(rule: &'static str, mut guards: Vec<&Credential>, errors: &mut Vec<ValidationError>) {
    guards.sort();
    guards.dedup();
    if !guards.is_empty() {
        let guards = guards.into_iter().map(name).collect();
        errors.push(ValidationError::DijkstraGuards { rule, guards });
    }
}

/// The two rules of the top level. Both are asked whatever the transaction's tag says.
pub(crate) fn check_guards(
    tx: &Transaction,
    utxo: &dyn UtxoLookup,
    errors: &mut Vec<ValidationError>,
) {
    let body = &tx.body;
    // `requiredGuards`: of every level, and only the top level's `guards` count.
    let subs = body.sub_transactions.iter();
    let of_subs = subs.flat_map(|sub| &sub.required_top_level_guards);
    let required = body.required_top_level_guards.iter().chain(of_subs);
    let present: HashSet<&Credential> = body.guards.iter().collect();
    let missing = required.map(|(guard, _)| guard);
    let missing = missing.filter(|guard| !present.contains(guard)).collect();
    fail("MissingRequiredGuards", missing, errors);
    if !body.required_top_level_guards.is_empty() {
        let provided = Provided::by(tx, utxo);
        check_guard_datums(&body.required_top_level_guards, &provided, errors);
    }
}

/// `validateGuardDatums` (`Rules/Utxow.hs:478-512`) for one level: a datum comes with a Plutus
/// script, and with nothing else. A script that no level provides is not judged.
pub(crate) fn check_guard_datums(
    required: &Required,
    provided: &Provided,
    errors: &mut Vec<ValidationError>,
) {
    let malformed = required.iter().filter(|(guard, datum)| match guard {
        Credential::Script(hash) if provided.natives.contains_key(hash) => datum.is_some(),
        Credential::Script(hash) => provided.plutus.contains_key(hash) && datum.is_none(),
        Credential::VerificationKey(_) => datum.is_some(),
    });
    let malformed = malformed.map(|(guard, _)| guard).collect();
    fail("MalformedGuardDatums", malformed, errors);
}
