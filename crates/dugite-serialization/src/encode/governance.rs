use crate::cbor::*;
use dugite_primitives::transaction::*;
use std::collections::BTreeMap;

use super::certificate::{encode_anchor, encode_credential, encode_rational};

/// Encode optional anchor
pub(crate) fn encode_optional_anchor(anchor: &Option<Anchor>) -> Vec<u8> {
    match anchor {
        Some(a) => encode_anchor(a),
        None => encode_null(),
    }
}

/// Encode a DRep
pub(crate) fn encode_drep(drep: &DRep) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    match drep {
        DRep::KeyHash(h) => {
            buf.extend(encode_uint(0));
            // CDDL `drep = [0, addr_keyhash]`, addr_keyhash = $hash28. The
            // stored Hash32 is the keyhash padded via `to_hash32_padded`
            // (leading 28 real bytes) — emit only those, mirroring
            // `read_drep`'s `read_hash28_cert` + re-pad. Emitting all 32 made
            // every synthetic DRep vote-delegation cert self-undecodable,
            // since `read_hash28_cert` hard-rejects any width but 28. Same
            // defect as #932's `encode_voter` StakePool arm (#948).
            buf.extend(encode_bytes(&h.as_bytes()[..28]));
        }
        DRep::ScriptHash(h) => {
            buf.extend(encode_uint(1));
            buf.extend(encode_hash28(h));
        }
        DRep::Abstain => {
            // [2] - single element
            return vec![0x81, 0x02];
        }
        DRep::NoConfidence => {
            // [3] - single element
            return vec![0x81, 0x03];
        }
    }
    buf
}

/// Encode voting procedures map.
///
/// Haskell `VotingProcedures` is `deriving newtype EncCBOR` over
/// `Map Voter (Map GovActionId VotingProcedure)` — the generic Map instance
/// at BOTH nesting levels — so `encodeMap` semantics apply independently at
/// each level (#932): definite header <= 23 entries, indefinite
/// (`0xbf` ... `0xff`) above.
pub fn encode_voting_procedures(
    procedures: &BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>>,
) -> Vec<u8> {
    let mut buf = encode_map_open(procedures.len());
    for (voter, actions) in super::ledger_order::voters_in_ledger_order(procedures) {
        buf.extend(encode_voter(voter));
        buf.extend(encode_map_open(actions.len()));
        for (action_id, procedure) in actions {
            buf.extend(encode_gov_action_id(action_id));
            buf.extend(encode_voting_procedure(procedure));
        }
        encode_map_close(&mut buf, actions.len());
    }
    encode_map_close(&mut buf, procedures.len());
    buf
}

/// Encode a `Voter` byte-exactly (`array(2)[discriminator, hash28]`).
///
/// `pub` for the same reason as [`encode_gov_action`]: `dugite-network`'s
/// LocalTxSubmission rejection encoder needs it to emit the `ConwayVoting`
/// arm of a `PlutusPurpose AsItem` inside `MissingRedeemers` (#1025).
pub fn encode_voter(voter: &Voter) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    match voter {
        Voter::ConstitutionalCommittee(cred) => {
            match cred {
                dugite_primitives::credentials::Credential::VerificationKey(_) => {
                    buf.extend(encode_uint(0));
                }
                dugite_primitives::credentials::Credential::Script(_) => {
                    buf.extend(encode_uint(1));
                }
            }
            buf.extend(encode_hash28(cred.to_hash()));
        }
        Voter::DRep(cred) => {
            match cred {
                dugite_primitives::credentials::Credential::VerificationKey(_) => {
                    buf.extend(encode_uint(2));
                }
                dugite_primitives::credentials::Credential::Script(_) => {
                    buf.extend(encode_uint(3));
                }
            }
            buf.extend(encode_hash28(cred.to_hash()));
        }
        Voter::StakePool(hash) => {
            buf.extend(encode_uint(4));
            // CDDL `voter = [4, pool_keyhash]`, pool_keyhash = $hash28. The
            // stored Hash32 is the keyhash padded via to_hash32_padded
            // (leading 28 real bytes) — emit only those, mirroring
            // read_voter's bstr(28) + re-pad. Emitting all 32 bytes made
            // synthetic SPO-vote re-encodes undecodable (issue #932 audit).
            buf.extend(encode_bytes(&hash.as_bytes()[..28]));
        }
    }
    buf
}

pub(crate) fn encode_gov_action_id(id: &GovActionId) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    buf.extend(encode_hash32(&id.transaction_id));
    buf.extend(encode_uint(id.action_index as u64));
    buf
}

pub(crate) fn encode_voting_procedure(proc: &VotingProcedure) -> Vec<u8> {
    let mut buf = encode_array_header(2);
    buf.extend(encode_uint(match proc.vote {
        Vote::No => 0,
        Vote::Yes => 1,
        Vote::Abstain => 2,
    }));
    buf.extend(encode_optional_anchor(&proc.anchor));
    buf
}

/// Encode a `ProposalProcedure` byte-exactly per Haskell `EncCBOR
/// ProposalProcedure` (`eras/conway/impl/src/Cardano/Ledger/Conway/Governance/Procedures.hs`):
/// `Rec ProposalProcedure !> To deposit !> To returnAddr !> To govAction !> To anchor`
/// i.e. a plain (untagged) `array(4)[deposit, return_addr, gov_action, anchor]`.
///
/// `pub` (not `pub(crate)`): reused by `dugite-network`'s LocalTxSubmission
/// rejection encoder to emit a byte-exact `InvalidPrevGovActionId` (GOV tag 8)
/// frame — the same encoder already used for transaction-body construction,
/// so both paths stay byte-identical by construction. See dugite issue #915.
pub fn encode_proposal_procedure(pp: &ProposalProcedure) -> Vec<u8> {
    let mut buf = encode_array_header(4);
    buf.extend(encode_uint(pp.deposit.0));
    buf.extend(encode_bytes(&pp.return_addr));
    buf.extend(encode_gov_action(&pp.gov_action));
    buf.extend(encode_anchor(&pp.anchor));
    buf
}

/// Encode a bare `GovAction` byte-exactly per Haskell `EncCBOR (GovAction era)`.
///
/// `pub` (not `pub(crate)`) for the same reason as
/// [`encode_proposal_procedure`]: `dugite-network`'s LocalTxSubmission
/// rejection encoder needs it to emit a byte-exact `MalformedProposal`
/// (GOV tag 1), whose Haskell payload is the whole `GovAction` (#1025).
/// Sharing the transaction-body encoder is what keeps the two byte-identical.
pub fn encode_gov_action(action: &GovAction) -> Vec<u8> {
    match action {
        GovAction::ParameterChange {
            prev_action_id,
            protocol_param_update,
            policy_hash,
        } => {
            let mut buf = encode_array_header(4);
            buf.extend(encode_uint(0));
            buf.extend(encode_optional_gov_action_id(prev_action_id));
            buf.extend(super::protocol_params::encode_protocol_param_update(
                protocol_param_update,
            ));
            match policy_hash {
                Some(h) => buf.extend(encode_hash28(h)),
                None => buf.extend(encode_null()),
            }
            buf
        }
        GovAction::HardForkInitiation {
            prev_action_id,
            protocol_version,
        } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(1));
            buf.extend(encode_optional_gov_action_id(prev_action_id));
            buf.extend(encode_array_header(2));
            buf.extend(encode_uint(protocol_version.0));
            buf.extend(encode_uint(protocol_version.1));
            buf
        }
        GovAction::TreasuryWithdrawals {
            withdrawals,
            policy_hash,
        } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(2));
            // Haskell: `To ws` on `Map AccountAddress Coin` — generic Map
            // instance — `encodeMap` semantics (#932).
            buf.extend(encode_map_open(withdrawals.len()));
            for (addr, amount) in super::ledger_order::accounts_in_ledger_order(withdrawals) {
                buf.extend(encode_bytes(addr));
                buf.extend(encode_uint(amount.0));
            }
            encode_map_close(&mut buf, withdrawals.len());
            match policy_hash {
                Some(h) => buf.extend(encode_hash28(h)),
                None => buf.extend(encode_null()),
            }
            buf
        }
        GovAction::NoConfidence { prev_action_id } => {
            let mut buf = encode_array_header(2);
            buf.extend(encode_uint(3));
            buf.extend(encode_optional_gov_action_id(prev_action_id));
            buf
        }
        GovAction::UpdateCommittee {
            prev_action_id,
            members_to_remove,
            members_to_add,
            threshold,
        } => {
            let mut buf = encode_array_header(5);
            buf.extend(encode_uint(4));
            buf.extend(encode_optional_gov_action_id(prev_action_id));
            // Haskell: `Set (Credential ColdCommitteeRole)` through
            // `encodeSet`: tag 258 (a `GovAction` exists only from PV 9, so
            // the PV >= 9 gate always holds), elements in `Credential`'s
            // ledger order (script credentials first), each once.
            let remove = super::ledger_order::credential_set_in_ledger_order(members_to_remove);
            buf.extend(encode_tag(258));
            buf.extend(encode_array_open(remove.len()));
            for cred in &remove {
                buf.extend(encode_credential(cred));
            }
            encode_array_close(&mut buf, remove.len());
            // Haskell: `To new` on `Map (Credential ColdCommitteeRole)
            // EpochNo` — generic Map instance — `encodeMap` semantics (#932).
            buf.extend(encode_map_open(members_to_add.len()));
            for (cred, epoch) in super::ledger_order::credential_map_in_ledger_order(members_to_add)
            {
                buf.extend(encode_credential(cred));
                buf.extend(encode_uint(*epoch));
            }
            encode_map_close(&mut buf, members_to_add.len());
            buf.extend(encode_rational(threshold));
            buf
        }
        GovAction::NewConstitution {
            prev_action_id,
            constitution,
        } => {
            let mut buf = encode_array_header(3);
            buf.extend(encode_uint(5));
            buf.extend(encode_optional_gov_action_id(prev_action_id));
            buf.extend(encode_array_header(2));
            buf.extend(encode_anchor(&constitution.anchor));
            match &constitution.script_hash {
                Some(h) => buf.extend(encode_hash28(h)),
                None => buf.extend(encode_null()),
            }
            buf
        }
        GovAction::InfoAction => {
            let mut buf = encode_array_header(1);
            buf.extend(encode_uint(6));
            buf
        }
    }
}

pub(crate) fn encode_optional_gov_action_id(id: &Option<GovActionId>) -> Vec<u8> {
    match id {
        Some(id) => encode_gov_action_id(id),
        None => encode_null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::transaction::{
        Anchor, Constitution, GovAction, GovActionId, ProposalProcedure, ProtocolParamUpdate, Vote,
        Voter, VotingProcedure,
    };
    use dugite_primitives::value::Lovelace;

    // ── helpers ──────────────────────────────────────────────────────────────

    fn hash32(byte: u8) -> Hash32 {
        Hash32::from_bytes([byte; 32])
    }

    fn hash28(byte: u8) -> Hash28 {
        Hash28::from_bytes([byte; 28])
    }

    fn anchor(byte: u8) -> Anchor {
        Anchor {
            url: "https://example.com".to_string(),
            data_hash: hash32(byte),
        }
    }

    fn gov_action_id(byte: u8) -> GovActionId {
        GovActionId {
            transaction_id: hash32(byte),
            action_index: 0,
        }
    }

    // ── encode_drep ──────────────────────────────────────────────────────────

    /// DRep::KeyHash encodes as array(2) [0, bstr(32)]
    #[test]
    fn test_encode_drep_keyhash() {
        let drep = DRep::KeyHash(hash32(0xAA));
        let encoded = encode_drep(&drep);

        // array(2) header
        assert_eq!(encoded[0], 0x82);
        // uint(0)
        assert_eq!(encoded[1], 0x00);
        // bstr(28) header: 0x58 0x1c. CDDL `drep = [0, addr_keyhash]` and
        // addr_keyhash = $hash28 — this test previously asserted 32 bytes,
        // pinning the #948 bug in place.
        assert_eq!(encoded[2], 0x58);
        assert_eq!(encoded[3], 28);
        // 28 bytes of 0xAA — the padding is NOT emitted
        assert_eq!(&encoded[4..], &[0xAAu8; 28]);
        assert_eq!(encoded.len(), 32); // 1 + 1 + 2 + 28
    }

    /// DRep::ScriptHash encodes as array(2) [1, bstr(28)]
    #[test]
    fn test_encode_drep_scripthash() {
        let drep = DRep::ScriptHash(hash28(0xBB));
        let encoded = encode_drep(&drep);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x01); // uint(1)
        assert_eq!(encoded[2], 0x58); // bstr, 1-byte length
        assert_eq!(encoded[3], 28);
        assert_eq!(&encoded[4..], &[0xBBu8; 28]);
        assert_eq!(encoded.len(), 32); // 1 + 1 + 2 + 28
    }

    /// DRep::Abstain encodes as [2] — array(1) containing uint(2)
    #[test]
    fn test_encode_drep_abstain() {
        let encoded = encode_drep(&DRep::Abstain);
        assert_eq!(encoded, vec![0x81, 0x02]);
    }

    /// DRep::NoConfidence encodes as [3] — array(1) containing uint(3)
    #[test]
    fn test_encode_drep_no_confidence() {
        let encoded = encode_drep(&DRep::NoConfidence);
        assert_eq!(encoded, vec![0x81, 0x03]);
    }

    // ── encode_voter ─────────────────────────────────────────────────────────

    /// ConstitutionalCommittee + VerificationKey → type tag 0
    #[test]
    fn test_encode_voter_cc_vkey() {
        let cred = Credential::VerificationKey(hash28(0x01));
        let voter = Voter::ConstitutionalCommittee(cred);
        let encoded = encode_voter(&voter);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x00); // uint(0) — CC+vkey
        assert_eq!(encoded[2], 0x58);
        assert_eq!(encoded[3], 28);
        assert_eq!(&encoded[4..], &[0x01u8; 28]);
    }

    /// ConstitutionalCommittee + Script → type tag 1
    #[test]
    fn test_encode_voter_cc_script() {
        let cred = Credential::Script(hash28(0x02));
        let voter = Voter::ConstitutionalCommittee(cred);
        let encoded = encode_voter(&voter);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x01); // uint(1) — CC+script
        assert_eq!(&encoded[4..], &[0x02u8; 28]);
    }

    /// DRep + VerificationKey → type tag 2
    #[test]
    fn test_encode_voter_drep_vkey() {
        let cred = Credential::VerificationKey(hash28(0x03));
        let voter = Voter::DRep(cred);
        let encoded = encode_voter(&voter);

        assert_eq!(encoded[0], 0x82);
        assert_eq!(encoded[1], 0x02); // uint(2) — DRep+vkey
        assert_eq!(&encoded[4..], &[0x03u8; 28]);
    }

    /// DRep + Script → type tag 3
    #[test]
    fn test_encode_voter_drep_script() {
        let cred = Credential::Script(hash28(0x04));
        let voter = Voter::DRep(cred);
        let encoded = encode_voter(&voter);

        assert_eq!(encoded[0], 0x82);
        assert_eq!(encoded[1], 0x03); // uint(3) — DRep+script
        assert_eq!(&encoded[4..], &[0x04u8; 28]);
    }

    /// StakePool → type tag 4, followed by the 28-byte pool keyhash.
    ///
    /// CDDL: `voter = [4, pool_keyhash]` with `pool_keyhash = $hash28`.
    /// `Voter::StakePool` stores the keyhash padded to `Hash32`
    /// (`Hash28::to_hash32_padded`, leading 28 bytes real, trailing 4 zero) —
    /// the wire form must emit ONLY the 28 real bytes, matching both Haskell
    /// and dugite's own `read_voter` (which reads bstr(28) and re-pads).
    #[test]
    fn test_encode_voter_stake_pool() {
        let mut padded = [0u8; 32];
        padded[..28].copy_from_slice(&[0x05u8; 28]);
        let voter = Voter::StakePool(Hash32::from_bytes(padded));
        let encoded = encode_voter(&voter);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x04); // uint(4) — StakePool
        assert_eq!(encoded[2], 0x58);
        assert_eq!(encoded[3], 28, "pool voter keyhash must be bstr(28)");
        assert_eq!(&encoded[4..], &[0x05u8; 28]);
        assert_eq!(encoded.len(), 32); // 1 + 1 + 2 + 28
    }

    // ── encode_gov_action_id ─────────────────────────────────────────────────

    /// GovActionId encodes as array(2) [tx_hash, action_index]
    #[test]
    fn test_encode_gov_action_id() {
        let id = GovActionId {
            transaction_id: hash32(0xCC),
            action_index: 3,
        };
        let encoded = encode_gov_action_id(&id);

        assert_eq!(encoded[0], 0x82); // array(2)
                                      // tx hash: 0x58 0x20 followed by 32 bytes
        assert_eq!(encoded[1], 0x58);
        assert_eq!(encoded[2], 0x20);
        assert_eq!(&encoded[3..35], &[0xCCu8; 32]);
        // action_index = 3 (small uint)
        assert_eq!(encoded[35], 0x03);
        assert_eq!(encoded.len(), 36);
    }

    // ── encode_voting_procedure ──────────────────────────────────────────────

    /// Vote::No without anchor encodes as array(2) [0, null]
    #[test]
    fn test_encode_voting_procedure_no_vote_no_anchor() {
        let proc = VotingProcedure {
            vote: Vote::No,
            anchor: None,
        };
        let encoded = encode_voting_procedure(&proc);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x00); // Vote::No = 0
        assert_eq!(encoded[2], 0xf6); // null
        assert_eq!(encoded.len(), 3);
    }

    /// Vote::Yes without anchor encodes as array(2) [1, null]
    #[test]
    fn test_encode_voting_procedure_yes_vote_no_anchor() {
        let proc = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let encoded = encode_voting_procedure(&proc);

        assert_eq!(encoded[0], 0x82);
        assert_eq!(encoded[1], 0x01); // Vote::Yes = 1
        assert_eq!(encoded[2], 0xf6); // null
    }

    /// Vote::Abstain without anchor encodes as array(2) [2, null]
    #[test]
    fn test_encode_voting_procedure_abstain_vote_no_anchor() {
        let proc = VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        };
        let encoded = encode_voting_procedure(&proc);

        assert_eq!(encoded[0], 0x82);
        assert_eq!(encoded[1], 0x02); // Vote::Abstain = 2
        assert_eq!(encoded[2], 0xf6); // null
    }

    /// VotingProcedure with anchor encodes anchor inline (not null)
    #[test]
    fn test_encode_voting_procedure_with_anchor() {
        let proc = VotingProcedure {
            vote: Vote::Yes,
            anchor: Some(anchor(0xDD)),
        };
        let encoded = encode_voting_procedure(&proc);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x01); // Yes = 1
                                      // Anchor starts at [2]: array(2) header
        assert_eq!(encoded[2], 0x82);
        // Encoded length must be more than 3 (there's an anchor)
        assert!(encoded.len() > 3);
    }

    // ── encode_voting_procedures ─────────────────────────────────────────────

    /// Empty voting procedures map encodes as map(0)
    #[test]
    fn test_encode_voting_procedures_empty() {
        let procs: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> = BTreeMap::new();
        let encoded = encode_voting_procedures(&procs);
        assert_eq!(encoded, vec![0xa0]); // map(0)
    }

    /// Single voter with one vote produces nested map structure
    #[test]
    fn test_encode_voting_procedures_single_entry() {
        let voter = Voter::StakePool(hash32(0x10));
        let action_id = gov_action_id(0x20);
        let proc = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let mut inner: BTreeMap<GovActionId, VotingProcedure> = BTreeMap::new();
        inner.insert(action_id, proc);
        let mut procs: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> = BTreeMap::new();
        procs.insert(voter, inner);

        let encoded = encode_voting_procedures(&procs);
        // Outer map(1)
        assert_eq!(encoded[0], 0xa1);
        // Voter is first entry (StakePool = array(2) [4, hash32])
        assert_eq!(encoded[1], 0x82); // array(2) for voter
        assert_eq!(encoded[2], 0x04); // StakePool type tag
    }

    // ── encode_proposal_procedure ────────────────────────────────────────────

    /// ProposalProcedure encodes as array(4) [deposit, return_addr, gov_action, anchor]
    #[test]
    fn test_encode_proposal_procedure_info_action() {
        let pp = ProposalProcedure {
            deposit: Lovelace(500_000_000),
            return_addr: vec![0xE0, 0x01, 0x02],
            gov_action: GovAction::InfoAction,
            anchor: anchor(0xEE),
        };
        let encoded = encode_proposal_procedure(&pp);

        assert_eq!(encoded[0], 0x84); // array(4)
                                      // Deposit 500_000_000 = 0x1DCD6500 — encodes as 0x1a 0x1d 0xcd 0x65 0x00
        assert_eq!(encoded[1], 0x1a);
        // return_addr bstr starts after deposit (5 bytes)
        // gov_action and anchor follow
        assert!(encoded.len() > 10);
    }

    // ── encode_gov_action ────────────────────────────────────────────────────

    /// GovAction::ParameterChange (tag 0) encodes as array(4)
    #[test]
    fn test_encode_gov_action_parameter_change() {
        let action = GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate::default()),
            policy_hash: None,
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x84); // array(4)
        assert_eq!(encoded[1], 0x00); // tag 0
        assert_eq!(encoded[2], 0xf6); // null (no prev_action_id)
        assert_eq!(encoded[3], 0xa0); // empty map (all-None ProtocolParamUpdate)
        assert_eq!(encoded[4], 0xf6); // null (no policy_hash)
        assert_eq!(encoded.len(), 5);
    }

    /// GovAction::HardForkInitiation (tag 1) encodes as array(3)
    #[test]
    fn test_encode_gov_action_hard_fork_initiation() {
        let action = GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (9, 0),
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x83); // array(3)
        assert_eq!(encoded[1], 0x01); // tag 1
        assert_eq!(encoded[2], 0xf6); // null (no prev_action_id)
        assert_eq!(encoded[3], 0x82); // array(2) for protocol_version
        assert_eq!(encoded[4], 0x09); // major = 9
        assert_eq!(encoded[5], 0x00); // minor = 0
        assert_eq!(encoded.len(), 6);
    }

    /// GovAction::TreasuryWithdrawals (tag 2) encodes as array(3)
    #[test]
    fn test_encode_gov_action_treasury_withdrawals() {
        let mut withdrawals = BTreeMap::new();
        withdrawals.insert(vec![0xE1, 0x02], Lovelace(1_000_000));
        let action = GovAction::TreasuryWithdrawals {
            withdrawals,
            policy_hash: None,
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x83); // array(3)
        assert_eq!(encoded[1], 0x02); // tag 2
        assert_eq!(encoded[2], 0xa1); // map(1) — one withdrawal
                                      // Withdrawal key: bstr(2) = 0x42 0xe1 0x02
        assert_eq!(encoded[3], 0x42);
        assert_eq!(encoded[4], 0xe1);
        assert_eq!(encoded[5], 0x02);
        // Amount 1_000_000: encodes as 0x1a 0x00 0x0f 0x42 0x40
        assert_eq!(encoded[6], 0x1a);
    }

    /// GovAction::NoConfidence (tag 3) encodes as array(2)
    #[test]
    fn test_encode_gov_action_no_confidence() {
        let action = GovAction::NoConfidence {
            prev_action_id: None,
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x82); // array(2)
        assert_eq!(encoded[1], 0x03); // tag 3
        assert_eq!(encoded[2], 0xf6); // null (no prev_action_id)
        assert_eq!(encoded.len(), 3);
    }

    /// GovAction::UpdateCommittee (tag 4) encodes as array(5)
    #[test]
    fn test_encode_gov_action_update_committee() {
        use dugite_primitives::transaction::Rational;
        let action = GovAction::UpdateCommittee {
            prev_action_id: None,
            members_to_remove: vec![],
            members_to_add: BTreeMap::new(),
            threshold: Rational {
                numerator: 2,
                denominator: 3,
            },
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x85); // array(5)
        assert_eq!(encoded[1], 0x04); // tag 4
        assert_eq!(encoded[2], 0xf6); // null (no prev_action_id)
                                      // `Set` removal list: tag 258 over array(0) — no members removed
        assert_eq!(&encoded[3..7], &[0xd9, 0x01, 0x02, 0x80]);
        assert_eq!(encoded[7], 0xa0); // map(0) — no members added
                                      // Rational: CBOR tag 30 = 0xd8 0x1e, then array(2) [2, 3]
        assert_eq!(encoded[8], 0xd8);
        assert_eq!(encoded[9], 0x1e);
        assert_eq!(encoded[10], 0x82);
        assert_eq!(encoded[11], 0x02);
        assert_eq!(encoded[12], 0x03);
        assert_eq!(encoded.len(), 13);
    }

    /// GovAction::NewConstitution (tag 5) encodes as array(3) with nested constitution
    #[test]
    fn test_encode_gov_action_new_constitution_no_script() {
        let action = GovAction::NewConstitution {
            prev_action_id: None,
            constitution: Constitution {
                anchor: anchor(0xF0),
                script_hash: None,
            },
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x83); // array(3)
        assert_eq!(encoded[1], 0x05); // tag 5
        assert_eq!(encoded[2], 0xf6); // null (no prev_action_id)
                                      // Constitution: array(2) [anchor, null]
        assert_eq!(encoded[3], 0x82); // array(2)
                                      // anchor follows (array(2) with url and data_hash)
        assert_eq!(encoded[4], 0x82);
        // script_hash: null at the end
        let last = *encoded.last().unwrap();
        assert_eq!(last, 0xf6);
    }

    /// GovAction::NewConstitution with a script hash
    #[test]
    fn test_encode_gov_action_new_constitution_with_script() {
        let action = GovAction::NewConstitution {
            prev_action_id: None,
            constitution: Constitution {
                anchor: anchor(0xF1),
                script_hash: Some(hash28(0xAB)),
            },
        };
        let encoded = encode_gov_action(&action);

        assert_eq!(encoded[0], 0x83); // array(3)
        assert_eq!(encoded[1], 0x05); // tag 5
                                      // Script hash bstr(28) should be last two fields
        assert_eq!(encoded[2], 0xf6); // null (no prev_action_id)
                                      // script_hash presence: last 30 bytes should be 0x58 0x1c <28 bytes>
        let sh_start = encoded.len() - 30;
        assert_eq!(encoded[sh_start], 0x58);
        assert_eq!(encoded[sh_start + 1], 28);
        assert_eq!(&encoded[sh_start + 2..], &[0xABu8; 28]);
    }

    /// GovAction::InfoAction (tag 6) encodes as array(1) [6]
    #[test]
    fn test_encode_gov_action_info_action() {
        let encoded = encode_gov_action(&GovAction::InfoAction);
        assert_eq!(encoded, vec![0x81, 0x06]);
    }

    // ── encode_optional_anchor ───────────────────────────────────────────────

    /// None anchor encodes as CBOR null
    #[test]
    fn test_encode_optional_anchor_none() {
        let encoded = encode_optional_anchor(&None);
        assert_eq!(encoded, vec![0xf6]);
    }

    /// Some anchor encodes as the anchor itself (not null)
    #[test]
    fn test_encode_optional_anchor_some() {
        let a = anchor(0x77);
        let encoded = encode_optional_anchor(&Some(a));
        // Should NOT be null; starts with array(2)
        assert_ne!(encoded, vec![0xf6]);
        assert_eq!(encoded[0], 0x82); // array(2)
    }

    // ── encode_optional_gov_action_id ────────────────────────────────────────

    /// None GovActionId encodes as CBOR null
    #[test]
    fn test_encode_optional_gov_action_id_none() {
        let encoded = encode_optional_gov_action_id(&None);
        assert_eq!(encoded, vec![0xf6]);
    }

    /// Some GovActionId encodes as array(2) [tx_hash, index]
    #[test]
    fn test_encode_optional_gov_action_id_some() {
        let id = gov_action_id(0x99);
        let encoded = encode_optional_gov_action_id(&Some(id));
        assert_eq!(encoded[0], 0x82); // array(2)
        assert_ne!(encoded, vec![0xf6]);
    }

    // ── #932: Haskell `encodeMap` semantics for governance Map fields ───────
    //
    // `VotingProcedures` (both nesting levels), `TreasuryWithdrawals`'
    // withdrawal map, and `UpdateCommittee`'s members-to-add map are all
    // plain Haskell `Map`s reached via the generic `EncCBOR (Map k v)`
    // instance (oracle-verified 2026-07-31) => `encodeMap`: definite header
    // for <= 23 entries, indefinite (0xbf ... 0xff) for > 23, independently
    // at every level.

    /// Distinct StakePool voter for index `i` (BTreeMap-ordered by hash).
    fn pool_voter(i: usize) -> Voter {
        let mut b = [0u8; 32];
        b[0] = (i / 256) as u8;
        b[1] = (i % 256) as u8;
        Voter::StakePool(Hash32::from_bytes(b))
    }

    /// Distinct GovActionId for index `i`.
    fn action_id_n(i: usize) -> GovActionId {
        let mut b = [0u8; 32];
        b[0] = (i / 256) as u8;
        b[1] = (i % 256) as u8;
        GovActionId {
            transaction_id: Hash32::from_bytes(b),
            action_index: 0,
        }
    }

    /// `n` gov actions, each voted No with no anchor (3-byte procedure).
    fn actions_n(n: usize) -> std::collections::BTreeMap<GovActionId, VotingProcedure> {
        (0..n)
            .map(|i| {
                (
                    action_id_n(i),
                    VotingProcedure {
                        vote: Vote::No,
                        anchor: None,
                    },
                )
            })
            .collect()
    }

    /// Outer voting-procedures map: 23 voters definite (0xb7), 24 indefinite.
    #[test]
    fn voting_procedures_outer_map_23_vs_24_voters_header_switch() {
        let procs23: std::collections::BTreeMap<_, _> =
            (0..23).map(|i| (pool_voter(i), actions_n(1))).collect();
        let enc23 = encode_voting_procedures(&procs23);
        assert_eq!(enc23[0], 0xb7, "23-voter outer map must stay definite");
        assert_ne!(*enc23.last().unwrap(), 0xff);

        let procs24: std::collections::BTreeMap<_, _> =
            (0..24).map(|i| (pool_voter(i), actions_n(1))).collect();
        let enc24 = encode_voting_procedures(&procs24);
        assert_eq!(enc24[0], 0xbf, "24-voter outer map must open indefinite");
        assert_eq!(*enc24.last().unwrap(), 0xff, "outer map break byte");
    }

    /// Inner per-voter action map switches independently of the outer map.
    /// Voter bytes are 36 long (0x82 0x04 0x58 0x20 + 32), so with a single
    /// voter the inner header sits at offset 37.
    #[test]
    fn voting_procedures_inner_map_23_vs_24_actions_header_switch() {
        // StakePool voter wire size: 0x82 + 0x04 + bstr(28) = 32 bytes
        // (pool keyhash is $hash28 — see test_encode_voter_stake_pool), so
        // the inner map header sits at offset 1 + 32 = 33.
        let mut procs23 = std::collections::BTreeMap::new();
        procs23.insert(pool_voter(0), actions_n(23));
        let enc23 = encode_voting_procedures(&procs23);
        assert_eq!(enc23[0], 0xa1, "outer map(1) stays definite");
        assert_eq!(enc23[33], 0xb7, "23-action inner map must stay definite");

        let mut procs24 = std::collections::BTreeMap::new();
        procs24.insert(pool_voter(0), actions_n(24));
        let enc24 = encode_voting_procedures(&procs24);
        assert_eq!(enc24[0], 0xa1, "outer map(1) stays definite");
        assert_eq!(enc24[33], 0xbf, "24-action inner map must open indefinite");
        assert_eq!(*enc24.last().unwrap(), 0xff, "inner map break byte");
    }

    /// 256-action inner map: indefinite saves exactly 1 byte over the
    /// 3-byte definite header (0xb9 0x01 0x00).
    /// Entry size: gov_action_id 36 (0x82 + hash32(34) + 0x00) +
    /// procedure 3 (0x82 0x00 0xf6) = 39 bytes.
    #[test]
    fn voting_procedures_inner_map_256_actions_indefinite_saves_one_byte() {
        let mut procs = std::collections::BTreeMap::new();
        procs.insert(pool_voter(0), actions_n(256));
        let enc = encode_voting_procedures(&procs);
        assert_eq!(enc[33], 0xbf);
        assert_eq!(*enc.last().unwrap(), 0xff);
        // 1 (outer 0xa1) + 32 (voter, bstr(28) form) + 1 (0xbf) + 256*39
        // + 1 (0xff) = 10019. Definite (0xb9 0x01 0x00) would be 10020.
        assert_eq!(enc.len(), 10019, "must be 1 byte shorter than definite");
    }

    /// `n` distinct 29-byte reward accounts, 1 lovelace each.
    fn reward_accounts_n(n: usize) -> std::collections::BTreeMap<Vec<u8>, Lovelace> {
        (0..n)
            .map(|i| {
                let mut addr = vec![0xe1u8; 29];
                addr[1] = (i / 256) as u8;
                addr[2] = (i % 256) as u8;
                (addr, Lovelace(1))
            })
            .collect()
    }

    /// TreasuryWithdrawals gov action: withdrawal map follows `encodeMap`.
    /// Wire prefix is array(3)[2, map, policy]: header byte sits at offset 2;
    /// policy None encodes as trailing 0xf6.
    #[test]
    fn treasury_withdrawals_map_23_vs_24_entries_header_switch() {
        let action23 = GovAction::TreasuryWithdrawals {
            withdrawals: reward_accounts_n(23),
            policy_hash: None,
        };
        let enc23 = encode_gov_action(&action23);
        assert_eq!(&enc23[..2], &[0x83, 0x02], "sanity: array(3), tag 2");
        assert_eq!(
            enc23[2], 0xb7,
            "23-entry withdrawals map must stay definite"
        );

        let action24 = GovAction::TreasuryWithdrawals {
            withdrawals: reward_accounts_n(24),
            policy_hash: None,
        };
        let enc24 = encode_gov_action(&action24);
        assert_eq!(
            enc24[2], 0xbf,
            "24-entry withdrawals map must open indefinite"
        );
        assert_eq!(
            enc24[enc24.len() - 2],
            0xff,
            "break byte must close the map (before the null policy)"
        );
        assert_eq!(*enc24.last().unwrap(), 0xf6, "policy None trails the map");
    }

    /// UpdateCommittee members-to-add map follows `encodeMap`. Prefix is
    /// array(5)[4, null, #6.258([]), map, threshold]: header byte sits at offset 7;
    /// threshold 1/2 encodes as the 5-byte tail 0xd8 0x1e 0x82 0x01 0x02.
    #[test]
    fn committee_members_map_23_vs_24_entries_header_switch() {
        use dugite_primitives::transaction::Rational;

        fn members_n(n: usize) -> std::collections::BTreeMap<Credential, u64> {
            (0..n)
                .map(|i| {
                    let mut b = [0u8; 28];
                    b[0] = i as u8;
                    (Credential::VerificationKey(Hash28::from_bytes(b)), i as u64)
                })
                .collect()
        }
        fn committee_action(n: usize) -> GovAction {
            GovAction::UpdateCommittee {
                prev_action_id: None,
                members_to_remove: vec![],
                members_to_add: members_n(n),
                threshold: Rational {
                    numerator: 1,
                    denominator: 2,
                },
            }
        }

        let enc23 = encode_gov_action(&committee_action(23));
        assert_eq!(
            &enc23[..7],
            &[0x85, 0x04, 0xf6, 0xd9, 0x01, 0x02, 0x80],
            "sanity: prefix (the removal set is tag 258)"
        );
        assert_eq!(enc23[7], 0xb7, "23-member map must stay definite");

        let enc24 = encode_gov_action(&committee_action(24));
        assert_eq!(enc24[7], 0xbf, "24-member map must open indefinite");
        // Break byte immediately precedes the 5-byte rational tail.
        assert_eq!(
            enc24[enc24.len() - 6],
            0xff,
            "break byte must close the map before the threshold"
        );
    }

    /// Distinct DRep key voter for index `i` (28-byte credential — the
    /// StakePool voter arm of `encode_voter` has a pre-existing hash-width
    /// asymmetry vs the decoder, unrelated to #932, so DRep voters are used
    /// for the roundtrip).
    fn drep_voter(i: usize) -> Voter {
        let mut b = [0u8; 28];
        b[0] = (i / 256) as u8;
        b[1] = (i % 256) as u8;
        Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(b)))
    }

    /// Decode-roundtrip: a Conway tx carrying an indefinite voting-procedures
    /// outer map (24 voters, one with 24 actions) and a TreasuryWithdrawals
    /// proposal with a 24-entry (indefinite) withdrawal map must decode back
    /// identically through the era-appropriate dispatch.
    #[test]
    fn indefinite_governance_maps_roundtrip_through_conway_decoder() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{
            OutputDatum, TransactionBody, TransactionInput, TransactionOutput,
            TransactionWitnessSet,
        };
        use dugite_primitives::value::Value;

        let mut voting: std::collections::BTreeMap<_, _> =
            (0..24).map(|i| (drep_voter(i), actions_n(1))).collect();
        voting.insert(drep_voter(0), actions_n(24));

        let proposal = ProposalProcedure {
            deposit: Lovelace(100_000_000),
            return_addr: vec![0xe1; 29],
            gov_action: GovAction::TreasuryWithdrawals {
                withdrawals: reward_accounts_n(24),
                policy_hash: None,
            },
            anchor: anchor(0x11),
        };

        let body = TransactionBody {
            inputs: vec![TransactionInput {
                transaction_id: Hash32::ZERO,
                index: 0,
            }],
            outputs: vec![TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Testnet,
                    payment: Credential::VerificationKey(Hash28::ZERO),
                }),
                value: Value {
                    coin: Lovelace(1_000_000),
                    multi_asset: std::collections::BTreeMap::new(),
                },
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(200_000),
            voting_procedures: voting.clone(),
            proposal_procedures: vec![proposal.clone()],
            ..Default::default()
        };
        let witness_set = TransactionWitnessSet {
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
        };
        let tx = dugite_primitives::transaction::Transaction {
            hash: Hash32::ZERO,
            era: dugite_primitives::era::Era::Conway,
            body,
            witness_set,
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        let encoded = crate::encode::encode_transaction(&tx);
        let decoded =
            crate::decode::decode_transaction(6, &encoded).expect("Conway tx must decode");
        assert_eq!(
            decoded.body.voting_procedures, voting,
            "indefinite voting-procedures maps must round-trip"
        );
        assert_eq!(
            decoded.body.proposal_procedures.len(),
            1,
            "proposal must survive"
        );
        match &decoded.body.proposal_procedures[0].gov_action {
            GovAction::TreasuryWithdrawals { withdrawals, .. } => {
                assert_eq!(
                    withdrawals,
                    &reward_accounts_n(24),
                    "indefinite treasury-withdrawals map must round-trip"
                );
            }
            other => panic!("expected TreasuryWithdrawals, got {other:?}"),
        }
    }

    // ── #948: DRep key hashes are bstr(28), not bstr(32) ──

    /// Every `drep` variant must round-trip through dugite's OWN decoder.
    ///
    /// This is the test that was missing: `encode_drep` emitted a 32-byte
    /// KeyHash while `read_drep` calls `read_hash28_cert`, which hard-rejects
    /// any width but 28 — so the encoder produced bytes its own decoder threw
    /// out, and nothing noticed.
    #[test]
    fn drep_variants_round_trip_through_our_own_decoder() {
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::DRep;

        let key28 = Hash28::from_bytes([0xAB; 28]);
        let cases = vec![
            DRep::KeyHash(key28.to_hash32_padded()),
            DRep::ScriptHash(Hash28::from_bytes([0xCD; 28])),
            DRep::Abstain,
            DRep::NoConfidence,
        ];

        for drep in cases {
            let enc = encode_drep(&drep);
            let decoded = crate::decode::era_conway::read_drep_for_test(
                &mut crate::decode::reader::Reader::new(&enc),
            )
            .unwrap_or_else(|e| panic!("{drep:?} must decode its own encoding: {e}"));
            assert_eq!(decoded, drep, "{drep:?} must round-trip unchanged");
        }
    }

    /// Pin the width explicitly: key 0 and key 1 both carry bstr(28), per
    /// `drep = [0, addr_keyhash] / [1, script_hash]` where both are $hash28.
    #[test]
    fn drep_key_and_script_hashes_are_both_28_bytes() {
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::DRep;

        for (drep, disc) in [
            (
                DRep::KeyHash(Hash28::from_bytes([0xAB; 28]).to_hash32_padded()),
                0u8,
            ),
            (DRep::ScriptHash(Hash28::from_bytes([0xCD; 28])), 1u8),
        ] {
            let enc = encode_drep(&drep);
            assert_eq!(enc[0], 0x82, "drep is a 2-element array");
            assert_eq!(enc[1], disc, "discriminator");
            assert_eq!(enc[2], 0x58, "bstr with 1-byte length header");
            assert_eq!(enc[3], 28, "{drep:?} hash must be 28 bytes, not 32");
            assert_eq!(enc.len(), 4 + 28, "no trailing padding bytes");
        }
    }

    // ── Governance round-trip through our OWN decoders ──
    //
    // This area has already produced two encode/decode asymmetries: #932
    // (`encode_voter` StakePool emitting 32B where CDDL wants bstr(28)) and
    // #948 (`encode_drep` KeyHash, same shape). Both were invisible to tests
    // that asserted the encoder's own output rather than reading it back.

    fn rt_anchor() -> Anchor {
        Anchor {
            url: "https://example.com/a.json".to_string(),
            data_hash: Hash32::from_bytes([0x9E; 32]),
        }
    }

    fn rt_action_id(b: u8) -> GovActionId {
        GovActionId {
            transaction_id: Hash32::from_bytes([b; 32]),
            action_index: 1,
        }
    }

    /// Every `GovAction` variant must decode back to itself.
    #[test]
    fn every_gov_action_round_trips_through_our_own_decoder() {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::{
            Constitution, GovAction, ProtocolParamUpdate, Rational,
        };
        use dugite_primitives::value::Lovelace;
        use std::collections::BTreeMap;

        let key = Credential::VerificationKey(Hash28::from_bytes([0x11; 28]));
        let script = Credential::Script(Hash28::from_bytes([0x22; 28]));
        let ppu = ProtocolParamUpdate {
            max_block_body_size: Some(90_112),
            ..Default::default()
        };

        let mut withdrawals: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        let mut ra = vec![0xe0u8];
        ra.extend_from_slice(&[0x33; 28]);
        withdrawals.insert(ra, Lovelace(1_000_000));

        let mut members_to_add: BTreeMap<Credential, u64> = BTreeMap::new();
        members_to_add.insert(key.clone(), 12);

        let cases: Vec<GovAction> = vec![
            GovAction::InfoAction,
            GovAction::NoConfidence {
                prev_action_id: None,
            },
            GovAction::NoConfidence {
                prev_action_id: Some(rt_action_id(0xA1)),
            },
            GovAction::ParameterChange {
                prev_action_id: Some(rt_action_id(0xA2)),
                protocol_param_update: Box::new(ppu.clone()),
                policy_hash: None,
            },
            GovAction::ParameterChange {
                prev_action_id: None,
                protocol_param_update: Box::new(ppu),
                policy_hash: Some(Hash28::from_bytes([0x44; 28])),
            },
            GovAction::HardForkInitiation {
                prev_action_id: Some(rt_action_id(0xA3)),
                protocol_version: (11, 0),
            },
            GovAction::TreasuryWithdrawals {
                withdrawals: withdrawals.clone(),
                policy_hash: None,
            },
            GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: Some(Hash28::from_bytes([0x55; 28])),
            },
            GovAction::UpdateCommittee {
                prev_action_id: Some(rt_action_id(0xA4)),
                members_to_remove: vec![script.clone()],
                members_to_add,
                threshold: Rational {
                    numerator: 1,
                    denominator: 2,
                },
            },
            GovAction::NewConstitution {
                prev_action_id: None,
                constitution: Constitution {
                    anchor: rt_anchor(),
                    script_hash: Some(Hash28::from_bytes([0x66; 28])),
                },
            },
            GovAction::NewConstitution {
                prev_action_id: Some(rt_action_id(0xA5)),
                constitution: Constitution {
                    anchor: rt_anchor(),
                    script_hash: None,
                },
            },
        ];

        let mut failures = Vec::new();
        for action in &cases {
            let enc = encode_gov_action(action);
            match crate::decode::era_conway::read_gov_action_for_test(
                &mut crate::decode::reader::Reader::new(&enc),
                dugite_primitives::Era::Conway,
            ) {
                Err(e) => failures.push(format!("{action:?}\n     FAILED to decode: {e}")),
                Ok(d) if &d != action => failures.push(format!("{action:?}\n     became {d:?}")),
                Ok(_) => {}
            }
        }
        assert!(
            failures.is_empty(),
            "gov actions must decode to themselves:\n  - {}",
            failures.join("\n  - ")
        );
    }

    /// Every `Voter` discriminator (0-4) must decode back to itself. #932 fixed
    /// the StakePool arm; this pins all five.
    #[test]
    fn every_voter_round_trips_through_our_own_decoder() {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::Voter;

        let cases = vec![
            Voter::ConstitutionalCommittee(Credential::VerificationKey(Hash28::from_bytes(
                [0x11; 28],
            ))),
            Voter::ConstitutionalCommittee(Credential::Script(Hash28::from_bytes([0x22; 28]))),
            Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([0x33; 28]))),
            Voter::DRep(Credential::Script(Hash28::from_bytes([0x44; 28]))),
            Voter::StakePool(Hash28::from_bytes([0x55; 28]).to_hash32_padded()),
        ];

        let mut failures = Vec::new();
        for voter in &cases {
            let enc = encode_voter(voter);
            match crate::decode::era_conway::read_voter_for_test(
                &mut crate::decode::reader::Reader::new(&enc),
            ) {
                Err(e) => failures.push(format!("{voter:?} FAILED to decode: {e}")),
                Ok(d) if &d != voter => failures.push(format!("{voter:?} became {d:?}")),
                Ok(_) => {}
            }
        }
        assert!(
            failures.is_empty(),
            "voters must decode to themselves:\n  - {}",
            failures.join("\n  - ")
        );
    }

    /// `VotingProcedure` (vote + optional anchor) must round-trip.
    #[test]
    fn voting_procedures_round_trip_through_our_own_decoder() {
        use dugite_primitives::transaction::{Vote, VotingProcedure};

        for vote in [Vote::Yes, Vote::No, Vote::Abstain] {
            for anchor in [None, Some(rt_anchor())] {
                let proc = VotingProcedure {
                    vote: vote.clone(),
                    anchor: anchor.clone(),
                };
                let enc = encode_voting_procedure(&proc);
                let decoded = crate::decode::era_conway::read_voting_procedure_for_test(
                    &mut crate::decode::reader::Reader::new(&enc),
                )
                .unwrap_or_else(|e| panic!("{proc:?} must decode: {e}"));
                assert_eq!(decoded, proc, "{proc:?} must round-trip unchanged");
            }
        }
    }
}
