//! Ledger-order views of the collections a redeemer index points into.
//!
//! A redeemer `(tag, index)` names its purpose by POSITION in a ledger
//! collection. Dugite stores two of those collections in a container whose
//! iteration order is NOT the ledger's:
//!
//! * `TransactionBody::withdrawals` is a `BTreeMap<Vec<u8>, _>` keyed by the
//!   raw reward-account bytes, so it iterates in byte order, which puts key
//!   accounts (`0xE_`) before script accounts (`0xF_`).
//! * `TransactionBody::voting_procedures` is a `BTreeMap<Voter, _>` with the
//!   derived `Ord`, which puts `Key` before `Script` inside a voter.
//!
//! The ledger orders both with `Script < Key`. Every site that turns a
//! redeemer index into a purpose, or a purpose into an index, MUST go through
//! the helpers here and never `.keys().enumerate()` / `.keys().nth()` those
//! maps directly.
//!
//! Ledger orderings (cardano-ledger `f649f9751074d2ab3de033fc3912f29c9862c1f5`):
//!
//! | purpose | collection                | ordering                                              |
//! |---------|---------------------------|-------------------------------------------------------|
//! | Spend   | `Set TxIn`                | `TxIn` `Ord` = (`TxId`, `TxIx`)                       |
//! | Mint    | `Set PolicyID`            | `PolicyID` `Ord` = script hash bytes                  |
//! | Cert    | `StrictSeq TxCert`        | Conway (PV >= 9): list position. Alonzo/Babbage (PV < 9): list position, EXCEPT a repeated script certificate takes its FIRST occurrence's index |
//! | Reward  | `Map AccountAddress Coin` | `AccountAddress` `Ord` = (network, credential)        |
//! | Vote    | `Map Voter ...`           | `Voter` `Ord` = Committee < DRep < StakePool, per-credential `Script < Key` |
//! | Propose | `OSet ProposalProcedure`  | list position                                         |
//!
//! `Address.hs:183-187` (`AccountAddress` derives `Ord` over `(aaNetworkId,
//! aaId)`), `Credential.hs:98-101` (`ScriptHashObj` declared before
//! `KeyHashObj`), `Alonzo/UTxO.hs:385-392` (withdrawing purpose = position in
//! `Map.keys`), `Conway/Governance/Procedures.hs:338-342` (`Voter` `Ord`),
//! `Conway/UTxO.hs:85-87` (voting purpose = position in `Map.keys`).
//!
//! The Cert row is not one rule. `Conway/UTxO.hs:70-80` (`getConwayScriptsNeeded`)
//! is `zipAsIxItem` over the certificates, but Alonzo and Babbage use
//! `getAlonzoScriptsNeeded`, whose `addUniqueTxCertPurpose` (`Alonzo/UTxO.hs`)
//! advances the counter for every certificate and gives a script certificate
//! equal to an earlier one that earlier one's index. The Cert index is
//! therefore not a function of the body alone; it also depends on the protocol
//! version, and the Phase-1 sites that need it go through
//! `dugite-ledger`'s `cert_redeemer_indices`.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::transaction::Voter;

/// Compare two raw reward-account blobs in ledger `AccountAddress` order:
/// network id, then credential type with `Script < Key`, then the 28-byte
/// hash.
///
/// Header byte layout: high nibble `0xE` = key stake credential, `0xF` =
/// script stake credential; low nibble = network id (`Testnet` 0 <
/// `Mainnet` 1, the same order as the ledger `Network` `Ord`).
///
/// A blob that is not a well-formed reward account (short, or an unknown
/// header type) cannot be ordered by the ledger at all; such blobs sort AFTER
/// every well-formed one, by raw bytes, so the result stays a total order.
pub fn cmp_reward_account_ledger(a: &[u8], b: &[u8]) -> Ordering {
    /// `(network, credential rank, hash)`; `None` when malformed.
    fn key(blob: &[u8]) -> Option<(u8, u8, &[u8])> {
        if blob.len() != 29 {
            return None;
        }
        let header = blob[0];
        let rank = match header >> 4 {
            0xF => 0u8, // ScriptHashObj
            0xE => 1u8, // KeyHashObj
            _ => return None,
        };
        Some((header & 0x0F, rank, &blob[1..]))
    }
    match (key(a), key(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// The withdrawal accounts of a tx body in ledger order. The position in the
/// returned vector is the `Reward` redeemer index.
pub fn ledger_ordered_withdrawal_accounts<V>(withdrawals: &BTreeMap<Vec<u8>, V>) -> Vec<&Vec<u8>> {
    let mut keys: Vec<&Vec<u8>> = withdrawals.keys().collect();
    keys.sort_by(|a, b| cmp_reward_account_ledger(a, b));
    keys
}

/// The voters of a tx body in ledger order. The position in the returned
/// vector is the `Vote` redeemer index.
pub fn ledger_ordered_voters<V>(voting_procedures: &BTreeMap<Voter, V>) -> Vec<&Voter> {
    let mut keys: Vec<&Voter> = voting_procedures.keys().collect();
    keys.sort_by(|a, b| a.cmp_ledger(b));
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::Credential;
    use crate::hash::Hash28;

    fn acct(header: u8, fill: u8) -> Vec<u8> {
        let mut v = vec![header];
        v.extend_from_slice(&[fill; 28]);
        v
    }

    #[test]
    fn script_account_sorts_before_key_account() {
        let key = acct(0xe0, 0x11);
        let script = acct(0xf0, 0x99);
        // Byte order is the opposite of ledger order.
        assert!(key < script);
        assert_eq!(cmp_reward_account_ledger(&script, &key), Ordering::Less);
        assert_eq!(cmp_reward_account_ledger(&key, &script), Ordering::Greater);
    }

    #[test]
    fn same_credential_type_orders_by_hash() {
        assert_eq!(
            cmp_reward_account_ledger(&acct(0xf0, 1), &acct(0xf0, 2)),
            Ordering::Less
        );
        assert_eq!(
            cmp_reward_account_ledger(&acct(0xe0, 1), &acct(0xe0, 2)),
            Ordering::Less
        );
    }

    #[test]
    fn network_id_dominates_credential_type() {
        // testnet key account < mainnet script account, because the network
        // is the first component of `AccountAddress`.
        let testnet_key = acct(0xe0, 0x50);
        let mainnet_script = acct(0xf1, 0x10);
        assert_eq!(
            cmp_reward_account_ledger(&testnet_key, &mainnet_script),
            Ordering::Less
        );
        // And within one network the script still comes first.
        assert_eq!(
            cmp_reward_account_ledger(&acct(0xf1, 0x10), &acct(0xe1, 0x10)),
            Ordering::Less
        );
    }

    #[test]
    fn malformed_accounts_sort_last_and_order_is_total() {
        let good = acct(0xe0, 0x01);
        let short = vec![0xf0, 1, 2];
        let bad_type = acct(0x60, 0x01);
        assert_eq!(cmp_reward_account_ledger(&good, &short), Ordering::Less);
        assert_eq!(
            cmp_reward_account_ledger(&bad_type, &good),
            Ordering::Greater
        );
        assert_eq!(cmp_reward_account_ledger(&short, &short), Ordering::Equal);
    }

    #[test]
    fn withdrawal_accounts_are_returned_in_ledger_order() {
        let mut m: BTreeMap<Vec<u8>, u8> = BTreeMap::new();
        for (h, f) in [(0xe0, 0x01), (0xf0, 0x02), (0xe0, 0x03), (0xf0, 0x04)] {
            m.insert(acct(h, f), 0);
        }
        let ordered = ledger_ordered_withdrawal_accounts(&m);
        let got: Vec<(u8, u8)> = ordered.iter().map(|a| (a[0], a[1])).collect();
        assert_eq!(got, vec![(0xf0, 2), (0xf0, 4), (0xe0, 1), (0xe0, 3)]);
    }

    #[test]
    fn voters_are_returned_in_ledger_order() {
        let key = |b: u8| Credential::VerificationKey(Hash28::from_bytes([b; 28]));
        let script = |b: u8| Credential::Script(Hash28::from_bytes([b; 28]));
        let mut m: BTreeMap<Voter, u8> = BTreeMap::new();
        m.insert(
            Voter::StakePool(crate::hash::Hash32::from_bytes([1; 32])),
            0,
        );
        m.insert(Voter::DRep(key(0x0c)), 0);
        m.insert(Voter::DRep(script(0xae)), 0);
        m.insert(Voter::DRep(script(0xd1)), 0);
        m.insert(Voter::ConstitutionalCommittee(key(0x01)), 0);
        m.insert(Voter::ConstitutionalCommittee(script(0x02)), 0);
        let ordered = ledger_ordered_voters(&m);
        let expect = vec![
            Voter::ConstitutionalCommittee(script(0x02)),
            Voter::ConstitutionalCommittee(key(0x01)),
            Voter::DRep(script(0xae)),
            Voter::DRep(script(0xd1)),
            Voter::DRep(key(0x0c)),
            Voter::StakePool(crate::hash::Hash32::from_bytes([1; 32])),
        ];
        let got: Vec<Voter> = ordered.into_iter().cloned().collect();
        assert_eq!(got, expect);
    }
}
