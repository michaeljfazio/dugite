//! What makes two elements of a CBOR set the same element.
//!
//! From decoder version 9 Haskell refuses a set that repeats an element
//! (`decodeSetLikeEnforceNoDuplicates`, cardano-ledger 8af7a3a915
//! `cardano-ledger-binary/.../Decoding/Decoder.hs` L1057-1075; `decodeOSet` in
//! `cardano-data/.../OSet/Strict.hs` L109-110 is the same check). It compares the DECODED
//! elements with their `Ord`, so one value written in two encodings is a repeat.
//!
//! [`SetElement`] is that equality for each type a set can hold, and
//! [`Reader::read_set_strict`](super::reader::Reader::read_set_strict) cannot be called for a type
//! that does not state it. A type Haskell compares by its original bytes (`MemoBytes`, or a map
//! keyed by the hash of those bytes) must NOT implement it: native scripts and Plutus data are
//! read with
//! [`Reader::read_set_strict_by_original_bytes`](super::reader::Reader::read_set_strict_by_original_bytes).
//!
//! A ratio needs nothing here: [`Reader::read_rational`](super::reader::Reader::read_rational)
//! reduces it to lowest terms as it reads it, like Haskell's `%`, so 1/2 and 2/4 are equal.

use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::Hash28;
use dugite_primitives::transaction::{Certificate, GovAction, ProposalProcedure, TransactionInput};
use std::hash::Hash;

/// An element of a set that refuses repeats, compared by value as Haskell compares it.
pub(crate) trait SetElement {
    type Key: Eq + Hash;

    /// Two elements are the same element exactly when their keys are equal.
    fn set_key(&self) -> Self::Key;
}

/// Types whose derived equality is Haskell's derived `Ord`.
macro_rules! compared_as_is {
    ($($ty:ty),+ $(,)?) => {$(
        impl SetElement for $ty {
            type Key = $ty;

            fn set_key(&self) -> Self::Key {
                self.clone()
            }
        }
    )+};
}

compared_as_is!(
    // `TxIn` (`TxIn.hs` L70-71), `KeyHash`, `Credential` (`Credential.hs` L98-101).
    TransactionInput,
    Hash28,
    Credential,
);

/// The content of a Plutus script in a witness set. Haskell keys the scripts by `hashScript`, the
/// hash of the language and the content, not of the byte string's encoding
/// (`Alonzo/TxWits.hs` L754-770).
///
/// It has a type of its own because `Vec<u8>` must not be a [`SetElement`]: a new set of byte
/// strings would then compile with nobody having decided how Haskell compares its elements.
pub(crate) struct PlutusScriptContent(pub(crate) Vec<u8>);

impl SetElement for PlutusScriptContent {
    type Key = Vec<u8>;

    fn set_key(&self) -> Vec<u8> {
        self.0.clone()
    }
}

#[cfg(test)]
compared_as_is!(u64);

/// `ConwayTxCert` (`Conway/TxCert.hs` L676-680) and `DijkstraTxCert` (`Dijkstra/TxCert.hs`
/// L185-189) derive `Ord` down to `StakePoolParams` (`State/StakePool.hs` L461-473).
impl SetElement for Certificate {
    type Key = Certificate;

    fn set_key(&self) -> Certificate {
        let mut cert = self.clone();
        if let Certificate::PoolRegistration(params) = &mut cert {
            // `sppOwners :: Set (KeyHash Staking)`: the order written is not part of the value.
            params.pool_owners.sort_unstable();
        }
        cert
    }
}

/// `ProposalProcedure` and `GovAction` derive `Ord` (`Conway/Governance/Procedures.hs`
/// L543-549, L872-912).
impl SetElement for ProposalProcedure {
    type Key = ProposalProcedure;

    fn set_key(&self) -> ProposalProcedure {
        let mut proposal = self.clone();
        if let GovAction::UpdateCommittee {
            members_to_remove, ..
        } = &mut proposal.gov_action
        {
            // `Set (Credential ColdCommitteeRole)`: the order written is not compared.
            members_to_remove.sort_unstable();
        }
        proposal
    }
}
