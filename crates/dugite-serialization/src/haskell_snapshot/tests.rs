use super::cbor_utils::*;
use super::certstate::decode_certstate;
use super::decode_state_file;
use super::govstate::{decode_committee, decode_govstate};
use super::pparams::decode_pparams;
use super::praos::decode_praos_state;
use super::snapshots::decode_snapshots;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::{EpochNo, SlotNo};

// ── decode_uint ────────────────────────────────────────────────────────────────

#[test]
fn test_decode_uint_small() {
    // Values 0-23 are inline in the initial byte (additional info 0-23).
    assert_eq!(decode_uint(&[0x00]).unwrap(), (0, 1));
    assert_eq!(decode_uint(&[0x17]).unwrap(), (23, 1));
    // 24 requires a one-byte follow-on (additional info 24).
    assert_eq!(decode_uint(&[0x18, 0x18]).unwrap(), (24, 2));
    assert_eq!(decode_uint(&[0x18, 0xff]).unwrap(), (255, 2));
}

#[test]
fn test_decode_uint_large() {
    // Two-byte uint (additional info 25).
    assert_eq!(decode_uint(&[0x19, 0x01, 0x00]).unwrap(), (256, 3));
    // Four-byte uint (additional info 26).
    assert_eq!(
        decode_uint(&[0x1a, 0x00, 0x01, 0x00, 0x00]).unwrap(),
        (65536, 5)
    );
    // Eight-byte uint (additional info 27).
    assert_eq!(
        decode_uint(&[0x1b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2c]).unwrap(),
        (44, 9)
    );
}

#[test]
fn test_decode_uint_wrong_major() {
    // Major type 1 (negative integer) should be rejected by decode_uint.
    assert!(decode_uint(&[0x20]).is_err());
}

// ── decode_int ─────────────────────────────────────────────────────────────────

#[test]
fn test_decode_int_positive() {
    assert_eq!(decode_int(&[0x00]).unwrap(), (0, 1));
    assert_eq!(decode_int(&[0x0a]).unwrap(), (10, 1));
}

#[test]
fn test_decode_int_negative() {
    // 0x20 = major 1, info 0 → -1
    assert_eq!(decode_int(&[0x20]).unwrap(), (-1, 1));
    // 0x37 = major 1, info 23 → -24
    assert_eq!(decode_int(&[0x37]).unwrap(), (-24, 1));
}

#[test]
fn decode_int_refuses_what_does_not_fit_64_signed_bits() {
    let int = |major: u8, v: u64| {
        let wire = [&[(major << 5) | 27][..], &v.to_be_bytes()].concat();
        decode_int(&wire).map(|(v, _)| v)
    };
    let max = i64::MAX as u64;
    assert_eq!(int(0, max).unwrap(), i64::MAX);
    assert_eq!(int(1, max).unwrap(), i64::MIN);
    for v in [max + 1, u64::MAX] {
        for major in [0, 1] {
            assert!(int(major, v).is_err(), "major {major}, {v}");
        }
    }
}

// ── decode_array_len ───────────────────────────────────────────────────────────

#[test]
fn test_decode_array_len() {
    assert_eq!(decode_array_len(&[0x80]).unwrap(), (0, 1)); // array(0)
    assert_eq!(decode_array_len(&[0x82]).unwrap(), (2, 1)); // array(2)
    assert_eq!(decode_array_len(&[0x87]).unwrap(), (7, 1)); // array(7)
    assert_eq!(decode_array_len(&[0x98, 0x1f]).unwrap(), (31, 2)); // array(31)
}

#[test]
fn test_decode_array_len_wrong_major() {
    // 0xa0 = map(0) — not an array.
    assert!(decode_array_len(&[0xa0]).is_err());
}

// ── decode_map_len ─────────────────────────────────────────────────────────────

#[test]
fn test_decode_map_len_definite() {
    assert_eq!(decode_map_len(&[0xa0]).unwrap(), (Some(0), 1));
    assert_eq!(decode_map_len(&[0xa3]).unwrap(), (Some(3), 1));
}

#[test]
fn test_decode_map_len_indefinite() {
    // 0xbf = indefinite-length map
    assert_eq!(decode_map_len(&[0xbf]).unwrap(), (None, 1));
}

// ── decode_nonce ───────────────────────────────────────────────────────────────

#[test]
fn test_decode_nonce_neutral() {
    // array(1) [0] = NeutralNonce → zero hash
    let data = [0x81, 0x00];
    let (hash, consumed) = decode_nonce(&data).unwrap();
    assert_eq!(consumed, 2);
    assert_eq!(hash, Hash32::ZERO);
}

#[test]
fn test_decode_nonce_value() {
    // array(2) [1, bytes(32)] = Nonce carrying a hash value
    let mut data = vec![0x82, 0x01, 0x58, 0x20];
    data.extend_from_slice(&[0xab; 32]);
    let (hash, consumed) = decode_nonce(&data).unwrap();
    // 1 (array hdr) + 1 (tag uint) + 2 (bytes hdr) + 32 (payload) = 36
    assert_eq!(consumed, 36);
    assert_eq!(hash.as_bytes(), &[0xab; 32]);
}

#[test]
fn test_decode_nonce_invalid_tag() {
    // array(1) [2] — tag 2 is not valid for a Nonce
    let data = [0x81, 0x02];
    assert!(decode_nonce(&data).is_err());
}

// ── decode_with_origin_len ─────────────────────────────────────────────────────

#[test]
fn test_decode_with_origin_absent() {
    // array(0) = Origin
    let data = [0x80];
    let (present, consumed) = decode_with_origin_len(&data).unwrap();
    assert_eq!(consumed, 1);
    assert!(present.is_none());
}

#[test]
fn test_decode_with_origin_present() {
    // array(1) = At x; only the array header is consumed by this function
    let data = [0x81, 0x19, 0x04, 0x00]; // [1024]
    let (present, consumed) = decode_with_origin_len(&data).unwrap();
    assert_eq!(consumed, 1); // only the array header byte
    assert!(present.is_some());
}

#[test]
fn test_decode_with_origin_invalid_len() {
    // array(2) is neither Origin nor At — must error
    let data = [0x82, 0x01, 0x02];
    assert!(decode_with_origin_len(&data).is_err());
}

// ── decode_rational ────────────────────────────────────────────────────────────

#[test]
fn test_decode_rational_with_tag() {
    // tag(30) array(2) [3, 10]  =  3/10
    let data = [0xd8, 0x1e, 0x82, 0x03, 0x0a];
    let ((num, den), consumed) = decode_rational(&data).unwrap();
    assert_eq!(num, 3);
    assert_eq!(den, 10);
    assert_eq!(consumed, 5);
}

#[test]
fn test_decode_rational_no_tag() {
    // array(2) [0x19 0x02 0x41, 0x19 0x27 0x10]  =  [577, 10000]
    let data = [0x82, 0x19, 0x02, 0x41, 0x19, 0x27, 0x10];
    let ((num, den), consumed) = decode_rational(&data).unwrap();
    assert_eq!(num, 577);
    assert_eq!(den, 10000);
    assert_eq!(consumed, 7);
}

#[test]
fn test_decode_rational_small() {
    // Plain array(2) [1, 1]  = 1/1
    let data = [0x82, 0x01, 0x01];
    let ((num, den), consumed) = decode_rational(&data).unwrap();
    assert_eq!(num, 1);
    assert_eq!(den, 1);
    assert_eq!(consumed, 3);
}

// ── decode_credential ─────────────────────────────────────────────────────────

#[test]
fn test_decode_credential_keyhash() {
    // array(2) [0, bytes(28)]  = KeyHash credential
    let mut data = vec![0x82, 0x00, 0x58, 0x1c];
    data.extend_from_slice(&[0xaa; 28]);
    let ((tag, hash), consumed) = decode_credential(&data).unwrap();
    assert_eq!(tag, 0);
    assert_eq!(hash.as_bytes(), &[0xaa; 28]);
    // 1 (array hdr) + 1 (tag uint) + 2 (bytes hdr 0x58 0x1c) + 28 (payload) = 32
    assert_eq!(consumed, 32);
}

#[test]
fn test_decode_credential_scripthash() {
    // array(2) [1, bytes(28)]  = ScriptHash credential
    let mut data = vec![0x82, 0x01, 0x58, 0x1c];
    data.extend_from_slice(&[0xbb; 28]);
    let ((tag, hash), consumed) = decode_credential(&data).unwrap();
    assert_eq!(tag, 1);
    assert_eq!(hash.as_bytes(), &[0xbb; 28]);
    assert_eq!(consumed, 32);
}

// ── skip_cbor_value ────────────────────────────────────────────────────────────

#[test]
fn test_skip_uint() {
    assert_eq!(skip_cbor_value(&[0x05]).unwrap(), 1);
    assert_eq!(skip_cbor_value(&[0x18, 0x64]).unwrap(), 2);
}

#[test]
fn test_skip_bytes() {
    // bytes(4) 0x44 0x01 0x02 0x03 0x04
    assert_eq!(skip_cbor_value(&[0x44, 0x01, 0x02, 0x03, 0x04]).unwrap(), 5);
}

#[test]
fn test_skip_nested_array() {
    // array(2) [1, bytes(32)]
    let mut data = vec![0x82, 0x01, 0x58, 0x20];
    data.extend_from_slice(&[0x00; 32]);
    assert_eq!(skip_cbor_value(&data).unwrap(), 36);
}

#[test]
fn test_skip_map() {
    // map(1) {0 => 1}  =  0xa1 0x00 0x01
    assert_eq!(skip_cbor_value(&[0xa1, 0x00, 0x01]).unwrap(), 3);
}

#[test]
fn test_skip_tagged_value() {
    // tag(30) array(2) [1, 2]  = rational 1/2
    assert_eq!(skip_cbor_value(&[0xd8, 0x1e, 0x82, 0x01, 0x02]).unwrap(), 5);
}

// ── decode_null ───────────────────────────────────────────────────────────────

#[test]
fn test_decode_null_is_null() {
    assert_eq!(decode_null(&[0xf6]).unwrap(), (true, 1));
}

#[test]
fn test_decode_null_not_null() {
    // A non-null value: cursor should not be advanced.
    assert_eq!(decode_null(&[0x00]).unwrap(), (false, 0));
    assert_eq!(decode_null(&[0x80]).unwrap(), (false, 0));
}

// ── decode_bytes / decode_text ─────────────────────────────────────────────────

#[test]
fn test_decode_bytes_short() {
    // bytes(3) 0x41 0x42 0x43
    let data = [0x43, 0x41, 0x42, 0x43];
    let (b, n) = decode_bytes(&data).unwrap();
    assert_eq!(b, b"ABC");
    assert_eq!(n, 4);
}

#[test]
fn test_decode_text_short() {
    // text(5) "hello"  = 0x65 h e l l o
    let data = [0x65, b'h', b'e', b'l', b'l', b'o'];
    let (s, n) = decode_text(&data).unwrap();
    assert_eq!(s, "hello");
    assert_eq!(n, 6);
}

#[test]
fn test_decode_text_wrong_major() {
    // 0x43 is bytes(3), not text
    assert!(decode_text(&[0x43, 0x41, 0x42, 0x43]).is_err());
}

// ── decode_hash28 / decode_hash32 ─────────────────────────────────────────────

#[test]
fn test_decode_hash28_correct_length() {
    let mut data = vec![0x58, 0x1c]; // bytes(28)
    data.extend_from_slice(&[0xde; 28]);
    let (h, n) = decode_hash28(&data).unwrap();
    assert_eq!(h.as_bytes(), &[0xde; 28]);
    assert_eq!(n, 30);
}

#[test]
fn test_decode_hash28_wrong_length() {
    // bytes(32) should be rejected by decode_hash28
    let mut data = vec![0x58, 0x20];
    data.extend_from_slice(&[0x00; 32]);
    assert!(decode_hash28(&data).is_err());
}

#[test]
fn test_decode_hash32_correct_length() {
    let mut data = vec![0x58, 0x20]; // bytes(32)
    data.extend_from_slice(&[0xef; 32]);
    let (h, n) = decode_hash32(&data).unwrap();
    assert_eq!(h.as_bytes(), &[0xef; 32]);
    assert_eq!(n, 34);
}

#[test]
fn test_decode_hash32_wrong_length() {
    // bytes(28) should be rejected by decode_hash32
    let mut data = vec![0x58, 0x1c];
    data.extend_from_slice(&[0x00; 28]);
    assert!(decode_hash32(&data).is_err());
}

// ── decode_bigint_or_uint ─────────────────────────────────────────────────────

#[test]
fn test_decode_bigint_plain_uint() {
    assert_eq!(decode_bigint_or_uint(&[0x0a]).unwrap(), (10, 1));
}

#[test]
fn test_decode_bigint_tag2() {
    // tag(2) bytes(2) [0x01, 0x00]  = bignum 256
    let data = [0xc2, 0x42, 0x01, 0x00];
    let (v, n) = decode_bigint_or_uint(&data).unwrap();
    assert_eq!(v, 256);
    assert_eq!(n, 4);
}

// ── decode_pparams ─────────────────────────────────────────────────────────

/// Round-trip test against the real preview testnet PParams captured at
/// epoch 1259.  All expected values are verified against Koios on-chain data.
#[test]
fn test_decode_pparams_preview_epoch_1259() {
    let pp_cbor = include_bytes!("../../test_fixtures/preview_pparams_e1259.cbor");
    let (pp, consumed) = decode_pparams(pp_cbor).unwrap();

    // All bytes must be consumed — the fixture contains exactly one PParams value.
    assert_eq!(consumed, pp_cbor.len(), "not all bytes were consumed");

    // ── basic fee / size fields ──────────────────────────────────────────────
    assert_eq!(pp.min_fee_a, 44, "minFeeA");
    assert_eq!(pp.min_fee_b, 155381, "minFeeB");
    assert_eq!(pp.max_block_body_size, 90112, "maxBlockBodySize");
    assert_eq!(pp.max_tx_size, 16384, "maxTxSize");
    assert_eq!(pp.max_block_header_size, 1100, "maxBlockHeaderSize");

    // ── staking deposits ────────────────────────────────────────────────────
    assert_eq!(pp.key_deposit.0, 2_000_000, "keyDeposit");
    assert_eq!(pp.pool_deposit.0, 500_000_000, "poolDeposit");

    // ── economy parameters ───────────────────────────────────────────────────
    assert_eq!(pp.e_max, 18, "eMax");
    assert_eq!(pp.n_opt, 500, "nOpt");
    // a0 = 3/10
    assert_eq!(pp.a0.numerator, 3, "a0.num");
    assert_eq!(pp.a0.denominator, 10, "a0.den");
    // rho = 3/1000
    assert_eq!(pp.rho.numerator, 3, "rho.num");
    assert_eq!(pp.rho.denominator, 1000, "rho.den");
    // tau = 1/5
    assert_eq!(pp.tau.numerator, 1, "tau.num");
    assert_eq!(pp.tau.denominator, 5, "tau.den");

    // ── protocol version ─────────────────────────────────────────────────────
    assert_eq!(pp.protocol_version_major, 10, "protocolVersion.major");
    assert_eq!(pp.protocol_version_minor, 0, "protocolVersion.minor");

    // ── UTxO and pool minimums ────────────────────────────────────────────────
    assert_eq!(pp.min_pool_cost.0, 170_000_000, "minPoolCost");
    assert_eq!(pp.ada_per_utxo_byte.0, 4310, "adaPerUTxOByte");

    // ── cost models present ──────────────────────────────────────────────────
    assert!(
        pp.cost_models.plutus_v1.is_some(),
        "PlutusV1 cost model missing"
    );
    assert!(
        pp.cost_models.plutus_v2.is_some(),
        "PlutusV2 cost model missing"
    );
    assert!(
        pp.cost_models.plutus_v3.is_some(),
        "PlutusV3 cost model missing"
    );
    // Spot-check entry counts (matches cardano-node 10.x Conway cost models)
    assert_eq!(
        pp.cost_models.plutus_v1.as_ref().unwrap().len(),
        166,
        "PlutusV1 cost count"
    );
    assert_eq!(
        pp.cost_models.plutus_v2.as_ref().unwrap().len(),
        175,
        "PlutusV2 cost count"
    );
    assert_eq!(
        pp.cost_models.plutus_v3.as_ref().unwrap().len(),
        297,
        "PlutusV3 cost count"
    );

    // ── execution unit prices ────────────────────────────────────────────────
    // mem_price = 577/10000, step_price = 721/10000000
    assert_eq!(pp.execution_costs.mem_price.numerator, 577, "mem_price.num");
    assert_eq!(
        pp.execution_costs.mem_price.denominator, 10000,
        "mem_price.den"
    );
    assert_eq!(
        pp.execution_costs.step_price.numerator, 721,
        "step_price.num"
    );
    assert_eq!(
        pp.execution_costs.step_price.denominator, 10_000_000,
        "step_price.den"
    );

    // ── execution unit limits ────────────────────────────────────────────────
    assert_eq!(pp.max_tx_ex_units.mem, 16_500_000, "maxTxExUnits.mem");
    assert_eq!(
        pp.max_tx_ex_units.steps, 10_000_000_000,
        "maxTxExUnits.steps"
    );
    assert_eq!(pp.max_block_ex_units.mem, 72_000_000, "maxBlockExUnits.mem");
    assert_eq!(
        pp.max_block_ex_units.steps, 20_000_000_000,
        "maxBlockExUnits.steps"
    );

    // ── collateral ───────────────────────────────────────────────────────────
    assert_eq!(pp.max_val_size, 5000, "maxValSize");
    assert_eq!(pp.collateral_percentage, 150, "collateralPercentage");
    assert_eq!(pp.max_collateral_inputs, 3, "maxCollateralInputs");

    // ── Conway governance ────────────────────────────────────────────────────
    assert_eq!(pp.committee_min_size, 3, "committeeMinSize");
    assert_eq!(pp.committee_max_term_length, 365, "committeeMaxTermLength");
    assert_eq!(pp.gov_action_lifetime, 30, "govActionLifetime");
    assert_eq!(pp.gov_action_deposit.0, 100_000_000_000, "govActionDeposit");
    assert_eq!(pp.drep_deposit.0, 500_000_000, "dRepDeposit");
    assert_eq!(pp.drep_activity, 31, "dRepActivity");

    // ── ref script fee ───────────────────────────────────────────────────────
    // Haskell encodes as rational 15/1; we preserve the full rational.
    assert_eq!(
        pp.min_fee_ref_script_cost_per_byte,
        dugite_primitives::transaction::Rational {
            numerator: 15,
            denominator: 1,
        },
        "minFeeRefScriptCostPerByte"
    );

    // ── pool voting thresholds (all 51/100 on preview) ────────────────────────
    assert_eq!(
        pp.pvt_motion_no_confidence.numerator, 51,
        "pvtMotionNoConfidence.num"
    );
    assert_eq!(
        pp.pvt_motion_no_confidence.denominator, 100,
        "pvtMotionNoConfidence.den"
    );
    assert_eq!(
        pp.pvt_committee_normal.numerator, 51,
        "pvtCommitteeNormal.num"
    );
    assert_eq!(
        pp.pvt_committee_normal.denominator, 100,
        "pvtCommitteeNormal.den"
    );
    assert_eq!(
        pp.pvt_committee_no_confidence.numerator, 51,
        "pvtCommitteeNoConfidence.num"
    );
    assert_eq!(
        pp.pvt_committee_no_confidence.denominator, 100,
        "pvtCommitteeNoConfidence.den"
    );
    assert_eq!(pp.pvt_hard_fork.numerator, 51, "pvtHardFork.num");
    assert_eq!(pp.pvt_hard_fork.denominator, 100, "pvtHardFork.den");
    assert_eq!(
        pp.pvt_pp_security_group.numerator, 51,
        "pvtPPSecurityGroup.num"
    );
    assert_eq!(
        pp.pvt_pp_security_group.denominator, 100,
        "pvtPPSecurityGroup.den"
    );

    // ── DRep voting thresholds ────────────────────────────────────────────────
    // dvtMotionNoConfidence = 67/100
    assert_eq!(pp.dvt_no_confidence.numerator, 67, "dvtNoConfidence.num");
    assert_eq!(pp.dvt_no_confidence.denominator, 100, "dvtNoConfidence.den");
    // dvtCommitteeNormal = 67/100
    assert_eq!(
        pp.dvt_committee_normal.numerator, 67,
        "dvtCommitteeNormal.num"
    );
    // dvtCommitteeNoConfidence = 3/5
    assert_eq!(
        pp.dvt_committee_no_confidence.numerator, 3,
        "dvtCommitteeNoConfidence.num"
    );
    assert_eq!(
        pp.dvt_committee_no_confidence.denominator, 5,
        "dvtCommitteeNoConfidence.den"
    );
    // dvtUpdateToConstitution (→ dvt_constitution) = 3/4
    assert_eq!(pp.dvt_constitution.numerator, 3, "dvtConstitution.num");
    assert_eq!(pp.dvt_constitution.denominator, 4, "dvtConstitution.den");
    // dvtHardForkInitiation = 3/5
    assert_eq!(pp.dvt_hard_fork.numerator, 3, "dvtHardFork.num");
    assert_eq!(pp.dvt_hard_fork.denominator, 5, "dvtHardFork.den");
    // dvtPPNetworkGroup = 67/100
    assert_eq!(
        pp.dvt_pp_network_group.numerator, 67,
        "dvtPPNetworkGroup.num"
    );
    assert_eq!(
        pp.dvt_pp_network_group.denominator, 100,
        "dvtPPNetworkGroup.den"
    );
    // dvtPPGovGroup = 3/4
    assert_eq!(pp.dvt_pp_gov_group.numerator, 3, "dvtPPGovGroup.num");
    assert_eq!(pp.dvt_pp_gov_group.denominator, 4, "dvtPPGovGroup.den");
    // dvtTreasuryWithdrawal = 67/100
    assert_eq!(
        pp.dvt_treasury_withdrawal.numerator, 67,
        "dvtTreasuryWithdrawal.num"
    );
    assert_eq!(
        pp.dvt_treasury_withdrawal.denominator, 100,
        "dvtTreasuryWithdrawal.den"
    );
}

// ── decode_praos_state ─────────────────────────────────────────────────────────

/// Round-trip test against the real preview testnet PraosState captured at
/// epoch 1259.  Verifies nonces, opcert counter count, and last slot.
/// All expected values are cross-checked against on-chain data.
#[test]
fn test_decode_praos_state() {
    let data = include_bytes!("../../test_fixtures/preview_praos_e1259.cbor");
    let (praos, consumed) = decode_praos_state(data).unwrap();

    // Every byte in the fixture must be consumed — it contains exactly one value.
    assert_eq!(consumed, data.len(), "not all bytes consumed");

    // lastSlot should be the slot of the most recent block header at epoch 1259
    // boundary (108794365 verified from the Haskell node's ExtLedgerState dump).
    assert_eq!(praos.last_slot, Some(SlotNo(108_794_365)), "lastSlot");

    // The preview testnet has ~456 registered pools at epoch 1259.
    assert_eq!(
        praos.opcert_counters.len(),
        456,
        "oCertCounters entry count"
    );

    // All nonces must be non-zero: the entire point of this decoder is to fix
    // the bug where nonces were being silently zeroed out.
    assert_ne!(
        praos.evolving_nonce,
        Hash32::ZERO,
        "evolvingNonce must not be zero"
    );
    assert_ne!(
        praos.epoch_nonce,
        Hash32::ZERO,
        "epochNonce must not be zero"
    );
    assert_ne!(praos.lab_nonce, Hash32::ZERO, "labNonce must not be zero");
    assert_ne!(
        praos.last_epoch_block_nonce,
        Hash32::ZERO,
        "lastEpochBlockNonce must not be zero"
    );

    // Spot-check the epoch nonce value — verified against the Haskell node's
    // ledger state for preview epoch 1259.
    assert_eq!(
        hex::encode(praos.epoch_nonce.as_bytes()),
        "f778d4bbcfb2ff332d5eadc6726a8fe9148669832d50d995605ffa3870aa7b29",
        "epochNonce hex"
    );
}

// ── decode_certstate ──────────────────────────────────────────────────────────

/// Round-trip test against the real preview testnet CertState captured at
/// epoch 1259.  Verifies VState (DReps, committee), PState (pools), and
/// DState (accounts, genesis delegates) against known on-chain data.
#[test]
fn test_decode_certstate() {
    let data = include_bytes!("../../test_fixtures/preview_certstate_e1259.cbor");
    let (cert, consumed) = decode_certstate(data).unwrap();
    assert_eq!(consumed, data.len(), "not all bytes consumed");

    // ── VState ──────────────────────────────────────────────────────────────
    assert!(
        cert.vstate.dreps.len() > 8000,
        "expected >8000 DReps, got {}",
        cert.vstate.dreps.len()
    );
    assert_eq!(
        cert.vstate.committee_state.len(),
        8,
        "committee members count"
    );
    assert_eq!(cert.vstate.dormant_epochs, 0, "dormantEpochs");

    // ── PState ──────────────────────────────────────────────────────────────
    assert!(
        cert.pstate.stake_pools.len() > 600,
        "expected >600 pools, got {}",
        cert.pstate.stake_pools.len()
    );

    // Verify SAND pool (our test pool) exists with known parameters.
    let sand_pool_id = dugite_primitives::hash::Hash28::from_hex(
        "6954ec11cf7097a693721104139b96c54e7f3e2a8f9e7577630f7856",
    )
    .unwrap();
    let sand = cert
        .pstate
        .stake_pools
        .get(&sand_pool_id)
        .expect("SAND pool not found in PState");
    assert_eq!(sand.pledge, 1_000_000_000, "SAND pledge (1000 ADA)");
    assert_eq!(sand.cost, 170_000_000, "SAND cost (170 ADA)");
    assert_eq!(sand.deposit, 500_000_000, "SAND deposit (500 ADA)");

    // ── DState ──────────────────────────────────────────────────────────────
    assert!(
        cert.dstate.accounts.len() > 30000,
        "expected >30000 accounts, got {}",
        cert.dstate.accounts.len()
    );
    assert_eq!(
        cert.dstate.genesis_delegates.len(),
        7,
        "genesis delegates count"
    );
}

// ── decode_snapshots ──────────────────────────────────────────────────────────

/// Round-trip test against the real preview testnet SnapShots captured at
/// epoch 1259.  The fixture is in old format (array(3) per snapshot).
///
/// Expected sizes are cross-checked against Koios on-chain data for the
/// preview testnet at epoch 1259:
/// - ~9626 stakers in the mark snapshot
/// - ~10247 delegations in the mark snapshot
/// - ~664 pools in the mark snapshot
#[test]
fn test_decode_snapshots() {
    let data = include_bytes!("../../test_fixtures/preview_snapshots_e1259.cbor");
    let (snaps, consumed) = decode_snapshots(data).unwrap();

    // Every byte in the fixture must be consumed — the file contains exactly
    // one SnapShots value.
    assert_eq!(consumed, data.len(), "not all bytes consumed");

    // ── mark snapshot ────────────────────────────────────────────────────────
    // The mark snapshot is taken at the start of the epoch and has the most
    // recent stake picture; it is used to elect slot leaders.
    assert!(
        snaps.mark.stake.len() > 9000,
        "mark stake too small: {} entries",
        snaps.mark.stake.len()
    );
    assert!(
        snaps.mark.delegations.len() > 10000,
        "mark delegations too small: {} entries",
        snaps.mark.delegations.len()
    );
    assert!(
        snaps.mark.pool_params.len() > 600,
        "mark pool_params too small: {} entries",
        snaps.mark.pool_params.len()
    );

    // ── set snapshot ─────────────────────────────────────────────────────────
    // The set snapshot is taken one epoch earlier than mark and is used to
    // compute rewards for the current epoch.
    assert!(
        snaps.set.stake.len() > 9000,
        "set stake too small: {} entries",
        snaps.set.stake.len()
    );
    assert!(
        snaps.set.delegations.len() > 10000,
        "set delegations too small: {} entries",
        snaps.set.delegations.len()
    );
    assert!(
        snaps.set.pool_params.len() > 600,
        "set pool_params too small: {} entries",
        snaps.set.pool_params.len()
    );

    // ── go snapshot ──────────────────────────────────────────────────────────
    // The go snapshot is two epochs earlier and is the one actually used to
    // distribute rewards (mark/set/go shift each epoch boundary).
    assert!(
        snaps.go.stake.len() > 9000,
        "go stake too small: {} entries",
        snaps.go.stake.len()
    );
    assert!(
        snaps.go.delegations.len() > 10000,
        "go delegations too small: {} entries",
        snaps.go.delegations.len()
    );
    assert!(
        snaps.go.pool_params.len() > 600,
        "go pool_params too small: {} entries",
        snaps.go.pool_params.len()
    );

    // ── fee ──────────────────────────────────────────────────────────────────
    // The accumulated fee pot must be non-zero on a live testnet.
    assert!(snaps.fee > 0, "fee must be non-zero; got {}", snaps.fee);

    // ── spot-check SAND pool in mark snapshot ─────────────────────────────────
    // Verify that the SAND pool (our test pool) appears in the mark snapshot
    // with the expected pledge and cost from epoch 1259.
    let sand_pool_id = dugite_primitives::hash::Hash28::from_hex(
        "6954ec11cf7097a693721104139b96c54e7f3e2a8f9e7577630f7856",
    )
    .unwrap();
    let sand = snaps
        .mark
        .pool_params
        .get(&sand_pool_id)
        .expect("SAND pool not found in mark snapshot pool_params");
    assert_eq!(sand.pledge, 1_000_000_000, "SAND pledge (1000 ADA)");
    assert_eq!(sand.cost, 170_000_000, "SAND cost (170 ADA)");
    // VRF hash must be 32 bytes (not 28) — guard against wrong field offset.
    assert_eq!(
        sand.vrf_hash.as_bytes().len(),
        32,
        "SAND vrf_hash must be 32 bytes"
    );
}

// ── decode_govstate ───────────────────────────────────────────────────────────

/// Round-trip test against the real preview testnet GovState captured at
/// epoch 1259.  The fixture is the full `ConwayGovState array(7)` CBOR.
///
/// Expected values are verified against Koios on-chain data and the Haskell
/// node's `ExtLedgerState` dump for preview epoch 1259.
#[test]
fn test_decode_govstate() {
    let data = include_bytes!("../../test_fixtures/preview_govstate_e1259.cbor");
    let (gov, consumed) = decode_govstate(data, Era::Conway).unwrap();

    // Every byte in the fixture must be consumed — it contains exactly one
    // ConwayGovState value.
    assert_eq!(consumed, data.len(), "not all bytes consumed");

    // ── current protocol parameters ─────────────────────────────────────────
    // These values are cross-verified against Koios epoch_params for
    // preview epoch 1259.
    assert_eq!(gov.cur_pparams.min_fee_a, 44, "curPParams.minFeeA");
    assert_eq!(gov.cur_pparams.min_fee_b, 155_381, "curPParams.minFeeB");
    assert_eq!(
        gov.cur_pparams.protocol_version_major, 10,
        "curPParams.protocolVersion.major"
    );
    assert_eq!(gov.cur_pparams.n_opt, 500, "curPParams.nOpt");
    assert_eq!(
        gov.cur_pparams.gov_action_deposit.0, 100_000_000_000,
        "curPParams.govActionDeposit"
    );
    assert_eq!(
        gov.cur_pparams.drep_deposit.0, 500_000_000,
        "curPParams.dRepDeposit"
    );

    // ── previous protocol parameters ────────────────────────────────────────
    // On preview epoch 1259 there was no PParams update in the prior epoch,
    // so prevPParams matches curPParams for the fee parameters.
    assert_eq!(gov.prev_pparams.min_fee_a, 44, "prevPParams.minFeeA");
    assert_eq!(
        gov.prev_pparams.protocol_version_major, 10,
        "prevPParams.protocolVersion.major"
    );

    // ── raw CBOR blobs — non-empty ───────────────────────────────────────────
    // Proposals and DRep pulsing state are the two largest sub-structures;
    // both must be present on a live testnet.
    assert!(
        !gov.proposals_raw.is_empty(),
        "proposals_raw must be non-empty"
    );
    assert!(
        !gov.drep_pulsing_raw.is_empty(),
        "drep_pulsing_raw must be non-empty"
    );

    // ── committee — present on preview at epoch 1259 ─────────────────────────
    // The committee field holds active constitutional committee members; it is
    // non-empty on preview where governance is live.
    assert!(
        gov.committee_raw.is_some(),
        "committee must be Some on preview testnet"
    );
    assert!(
        !gov.committee_raw.as_ref().unwrap().is_empty(),
        "committee_raw must be non-empty"
    );

    // ── decode committee_raw and cross-check against Koios ──────────────────
    // Every value asserted here is cross-verified against Koios
    // `committee_info` for preview at epoch 1259 (gov_action14jvny… enacted
    // in epoch 1011-1042; no further UpdateCommittee actions between then
    // and the fixture epoch).  This is the end-to-end byte-level regression
    // for issue #485 (P0).
    let committee_bytes = gov.committee_raw.as_ref().unwrap();
    let (committee, consumed) = decode_committee(committee_bytes)
        .expect("decode_committee must succeed on real preview snapshot bytes");
    assert_eq!(
        consumed,
        committee_bytes.len(),
        "decode_committee must consume the entire committee_raw blob"
    );
    assert_eq!(
        committee.members.len(),
        8,
        "preview epoch 1259 has 8 committee members per Koios committee_info"
    );
    assert_eq!(
        committee.threshold,
        (2, 3),
        "preview committee threshold is 2/3"
    );
    // Spot-check three expected cold credentials (all script-typed per Koios:
    // cc_cold_has_script=true for all 8 members).  Sorted lookup so the test
    // is robust to CBOR map iteration order.
    let by_hash: std::collections::HashMap<_, _> = committee
        .members
        .iter()
        .map(|((tag, hash), expiry)| (hex::encode(hash.as_bytes()), (*tag, *expiry)))
        .collect();
    assert_eq!(
        by_hash
            .get("ff9babf23fef3f54ec29132c07a8e23807d7b395b143ecd8ff79f4c7")
            .copied(),
        Some((1, 1000)),
        "genesis member ff9babf2… is ScriptHash, expiry epoch 1000"
    );
    assert_eq!(
        by_hash
            .get("01a3c5b09f4b915a2f7f865daa1b601cd2b7c55c33fa616d11a9a9d2")
            .copied(),
        Some((1, 1007)),
        "added member 01a3c5b0… is ScriptHash, expiry epoch 1007"
    );
    assert_eq!(
        by_hash
            .get("6a0cd9563908692460413e08bef26eda0265ec23868fd1560d5cd42f")
            .copied(),
        Some((1, 1356)),
        "added member 6a0cd956… is ScriptHash, expiry epoch 1356"
    );

    // ── constitution ─────────────────────────────────────────────────────────
    let constitution = gov
        .constitution
        .as_ref()
        .expect("constitution must be present");
    // Anchor URL verified against on-chain governance metadata for preview.
    assert_eq!(
        constitution.anchor_url,
        "ipfs://bafkreifnwj6zpu3ixa4siz2lndqybyc5wnnt3jkwyutci4e2tmbnj3xrdm",
        "constitution anchor URL"
    );
    // Anchor hash verified against the Haskell node dump for preview epoch 1259.
    assert_eq!(
        hex::encode(constitution.anchor_hash.as_bytes()),
        "ca41a91f399259bcefe57f9858e91f6d00e1a38d6d9c63d4052914ea7bd70cb2",
        "constitution anchor hash"
    );
    // Script hash present — preview constitution has a guardrail script.
    assert!(
        constitution.script_hash.is_some(),
        "constitution script hash must be present on preview"
    );
    assert_eq!(
        hex::encode(constitution.script_hash.as_ref().unwrap().as_bytes()),
        "fa24fb305126805cf2164c161d852a0e7330cf988f1fe558cf7d4a64",
        "constitution script hash"
    );

    // ── futurePParams — PotentialPParamsUpdate(SNothing) ────────────────────
    // At epoch 1259 no PParams update was queued, so tag=2, value=None.
    assert_eq!(
        gov.future_pparams_tag, 2,
        "futurePParams tag must be 2 (Potential)"
    );
    assert!(
        gov.future_pparams.is_none(),
        "futurePParams value must be None (SNothing)"
    );
}

// ── decode_state_file diagnostic ─────────────────────────────────────────────

/// Diagnostic: decode an arbitrary on-disk ExtLedgerState pointed to by the
/// `DUGITE_DIAG_STATE_FILE` env var and report whether the decoder accepts
/// it.  Used during investigation of decode_state_file failures on the
/// current preview snapshot format.
#[test]
#[ignore = "diagnostic — set DUGITE_DIAG_STATE_FILE to an on-disk state binary"]
fn test_diag_decode_state_file() {
    let Ok(path) = std::env::var("DUGITE_DIAG_STATE_FILE") else {
        panic!("DUGITE_DIAG_STATE_FILE env var must be set");
    };
    let data = std::fs::read(&path).expect("read state file");
    eprintln!(
        "DIAG file_size={} first_bytes={:02x?}",
        data.len(),
        &data[..32]
    );
    match decode_state_file(&data) {
        Ok(s) => {
            eprintln!(
                "DIAG decoded OK epoch={} tip_slot={} tip_block_no={}",
                s.epoch.0, s.tip_slot.0, s.tip_block_no
            );
        }
        Err(e) => panic!("DIAG decode failed: {}", e),
    }
}

// ── decode_state_file (full ExtLedgerState) ───────────────────────────────────

/// End-to-end test: decode the full 16MB preview epoch 1259 state file,
/// navigating the HFC telescope and wiring all sub-decoders together.
///
/// All expected values are cross-verified against the Haskell node's
/// `ExtLedgerState` dump and Koios on-chain data for preview epoch 1259.
#[test]
#[ignore = "needs test_fixtures/preview_state_e1259.bin: 16 MB, from preview's Mithril ancillary archive"]
fn test_decode_full_state_file() {
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test_fixtures/preview_state_e1259.bin");
    let data = std::fs::read(&fixture_path).unwrap();
    let state = decode_state_file(&data).unwrap();

    // ── Tip ─────────────────────────────────────────────────────────────────
    assert_eq!(state.tip_slot, SlotNo(108_794_365), "tip_slot");
    assert_eq!(state.tip_block_no, 4_168_174, "tip_block_no");
    assert_ne!(state.tip_hash, Hash32::ZERO, "tip_hash must not be zero");

    // ── Epoch ───────────────────────────────────────────────────────────────
    assert_eq!(state.epoch, EpochNo(1259), "epoch");
    assert_eq!(
        state.new_epoch_state.epoch,
        EpochNo(1259),
        "new_epoch_state.epoch"
    );

    // ── Treasury / reserves ─────────────────────────────────────────────────
    // Values verified against Koios totals endpoint for preview epoch 1259.
    assert_eq!(
        state.new_epoch_state.treasury, 6_565_463_297_854_481,
        "treasury"
    );
    assert_eq!(
        state.new_epoch_state.reserves, 8_198_151_574_246_707,
        "reserves"
    );

    // ── Protocol parameters (from GovState) ─────────────────────────────────
    assert_eq!(state.new_epoch_state.cur_pparams.min_fee_a, 44, "minFeeA");
    assert_eq!(
        state.new_epoch_state.cur_pparams.min_fee_b, 155_381,
        "minFeeB"
    );
    assert_eq!(
        state.new_epoch_state.cur_pparams.protocol_version_major, 10,
        "protocolVersion.major"
    );
    assert_eq!(
        state.new_epoch_state.cur_pparams.protocol_version_minor, 0,
        "protocolVersion.minor"
    );
    assert_eq!(state.new_epoch_state.cur_pparams.n_opt, 500, "nOpt");

    // ── PraosState nonces (must be non-zero — this was THE bug) ─────────────
    assert_ne!(
        state.praos_state.epoch_nonce,
        Hash32::ZERO,
        "epoch_nonce must not be zero"
    );
    assert_ne!(
        state.praos_state.lab_nonce,
        Hash32::ZERO,
        "lab_nonce must not be zero"
    );
    assert_ne!(
        state.praos_state.evolving_nonce,
        Hash32::ZERO,
        "evolving_nonce must not be zero"
    );
    assert_ne!(
        state.praos_state.last_epoch_block_nonce,
        Hash32::ZERO,
        "last_epoch_block_nonce must not be zero"
    );

    // Spot-check epoch nonce hex (verified against Haskell node).
    assert_eq!(
        hex::encode(state.praos_state.epoch_nonce.as_bytes()),
        "f778d4bbcfb2ff332d5eadc6726a8fe9148669832d50d995605ffa3870aa7b29",
        "epoch_nonce hex"
    );

    // ── Opcert counters ─────────────────────────────────────────────────────
    assert_eq!(
        state.praos_state.opcert_counters.len(),
        456,
        "opcert_counters count"
    );

    // ── Last slot ───────────────────────────────────────────────────────────
    assert_eq!(
        state.praos_state.last_slot,
        Some(SlotNo(108_794_365)),
        "praos last_slot"
    );

    // ── Pools (PState) ──────────────────────────────────────────────────────
    assert!(
        state.new_epoch_state.cert_state.pstate.stake_pools.len() > 600,
        "expected >600 pools, got {}",
        state.new_epoch_state.cert_state.pstate.stake_pools.len()
    );

    // ── Delegations (DState) ────────────────────────────────────────────────
    assert!(
        state.new_epoch_state.cert_state.dstate.accounts.len() > 30_000,
        "expected >30000 accounts, got {}",
        state.new_epoch_state.cert_state.dstate.accounts.len()
    );

    // ── DReps (VState) ──────────────────────────────────────────────────────
    assert!(
        state.new_epoch_state.cert_state.vstate.dreps.len() > 8000,
        "expected >8000 DReps, got {}",
        state.new_epoch_state.cert_state.vstate.dreps.len()
    );

    // ── Snapshots ───────────────────────────────────────────────────────────
    assert!(
        state.new_epoch_state.snapshots.mark.stake.len() > 9000,
        "mark stake too small: {}",
        state.new_epoch_state.snapshots.mark.stake.len()
    );
    assert!(
        state.new_epoch_state.snapshots.fee > 0,
        "snapshot fee must be non-zero"
    );

    // ── Pool distribution ───────────────────────────────────────────────────
    assert!(
        state.new_epoch_state.pool_distr.len() > 600,
        "expected >600 pool_distr entries, got {}",
        state.new_epoch_state.pool_distr.len()
    );
    assert!(
        state.new_epoch_state.pool_distr_total_stake > 0,
        "pool_distr_total_stake must be > 0"
    );

    // ── Instant stake ───────────────────────────────────────────────────────
    assert!(
        state.new_epoch_state.instant_stake.len() > 9000,
        "expected >9000 instant_stake entries, got {}",
        state.new_epoch_state.instant_stake.len()
    );

    // ── Blocks made maps ────────────────────────────────────────────────────
    // At epoch boundary, blocksMadeCur should have entries (pools made blocks).
    // blocksMadePrev may be empty if the snapshot is at the very start of an epoch.
    assert!(
        !state.new_epoch_state.blocks_made_cur.is_empty()
            || !state.new_epoch_state.blocks_made_prev.is_empty(),
        "at least one blocks_made map must be non-empty"
    );

    // ── GovState ────────────────────────────────────────────────────────────
    assert!(
        !state.new_epoch_state.gov_state.proposals_raw.is_empty(),
        "proposals_raw must be non-empty"
    );
    assert!(
        state.new_epoch_state.gov_state.constitution.is_some(),
        "constitution must be present"
    );

    // ── Deposited / fees / donation ─────────────────────────────────────────
    assert!(state.new_epoch_state.deposited > 0, "deposited must be > 0");
    // fees can be zero at epoch boundary, but deposited should always be > 0
    // on an active testnet.
}

// ── decode_committee ──────────────────────────────────────────────────────────

/// Decodes a hand-built `Committee era` value containing two members and a
/// 2/3 threshold.  This isolates the decoder's structural correctness without
/// depending on a full snapshot fixture.
///
/// Wire format:
///   array(2) [
///     map(2) {
///       array(2)[0, bytes(28) = 0xa1*28] => uint(1007),
///       array(2)[1, bytes(28) = 0xb2*28] => uint(1356),
///     },
///     tag(30) array(2) [2, 3],
///   ]
#[test]
fn test_decode_committee_two_members_and_threshold() {
    // outer array(2), map(2), then member 1: array(2)[0 KeyHash, bytes(28)]
    let mut data: Vec<u8> = vec![0x82, 0xa2, 0x82, 0x00, 0x58, 0x1c];
    data.extend(std::iter::repeat_n(0xa1u8, 28));
    // expiry 1007 = 0x19 0x03 0xef (2-byte uint)
    data.extend_from_slice(&[0x19, 0x03, 0xef]);
    // member 2: array(2)[1 ScriptHash, bytes(28)]
    data.extend_from_slice(&[0x82, 0x01, 0x58, 0x1c]);
    data.extend(std::iter::repeat_n(0xb2u8, 28));
    // expiry 1356 = 0x19 0x05 0x4c
    data.extend_from_slice(&[0x19, 0x05, 0x4c]);
    // threshold: tag(30) array(2) [2, 3]
    data.extend_from_slice(&[0xd8, 0x1e, 0x82, 0x02, 0x03]);

    let (committee, consumed) = decode_committee(&data).expect("decode_committee must succeed");

    assert_eq!(consumed, data.len(), "all bytes must be consumed");
    assert_eq!(committee.members.len(), 2, "exactly 2 members");

    let (cred0, expiry0) = &committee.members[0];
    assert_eq!(cred0.0, 0, "first member is KeyHash (tag 0)");
    assert_eq!(cred0.1.as_bytes(), &[0xa1u8; 28], "first member hash");
    assert_eq!(*expiry0, 1007, "first member expiry");

    let (cred1, expiry1) = &committee.members[1];
    assert_eq!(cred1.0, 1, "second member is ScriptHash (tag 1)");
    assert_eq!(cred1.1.as_bytes(), &[0xb2u8; 28], "second member hash");
    assert_eq!(*expiry1, 1356, "second member expiry");

    assert_eq!(committee.threshold, (2, 3), "threshold is 2/3");
}

// ── #504 regression: real preprod ExtLedgerState decode round-trip ────────────
//
// Decodes a real preprod ancillary state file. This caught the bug where
// futureStakePoolParams was decoded with the StakePoolState shape instead
// of the PoolParams shape: a real preprod snapshot containing a single
// pending pool registration triggered the regression.
#[test]
#[ignore = "needs a preprod Mithril ancillary state file (28 MB) at DUGITE_HASKELL_STATE_FILE"]
fn decode_state_file_preprod_haskell_snapshot_regression_504() {
    let path = std::env::var("DUGITE_HASKELL_STATE_FILE")
        .expect("DUGITE_HASKELL_STATE_FILE names the state file");
    let data = std::fs::read(&path).expect("the state file is readable");
    super::decode_state_file(&data).expect(
        "decode_state_file must succeed on a real preprod Haskell ancillary snapshot \
         (regression for #504: PoolParams ≠ StakePoolState)",
    );
}

/// The first epoch of every era in a `state` file that cardano-node wrote on a public
/// network, against the network's history: the epochs in which the protocol versions 2, 3, 4,
/// 5, 7 and 9 came into force (Koios, `epoch_params`, read on 2026-12-24). On preview the
/// chain starts in Alonzo.
#[test]
#[ignore = "needs a state file: DUGITE_HASKELL_STATE_FILE, and its network in DUGITE_HASKELL_STATE_NETWORK"]
fn a_real_state_file_gives_the_first_epochs_of_its_network() {
    let var = |name| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let network = var("DUGITE_HASKELL_STATE_NETWORK");
    let known = match network.as_str() {
        "mainnet" => [208, 236, 251, 290, 365, 507],
        "preprod" => [4, 5, 6, 7, 12, 163],
        "preview" => [0, 0, 0, 0, 3, 646],
        other => panic!("{other:?} is not mainnet, preprod or preview"),
    };
    let data = std::fs::read(var("DUGITE_HASKELL_STATE_FILE")).expect("the state file");
    let state = decode_state_file(&data).expect("it decodes");
    use dugite_primitives::era::Era::*;
    let eras = [Shelley, Allegra, Mary, Alonzo, Babbage, Conway];
    let known: Vec<_> = eras.into_iter().zip(known.map(EpochNo)).collect();
    assert_eq!(state.era_starts, known);
}

// ── NonMyopic (#1067) ──────────────────────────────────────────────────────────

/// The same cardano-node 11.0.1 capture the encoder fixture pins, decoded from
/// the other direction.
///
/// The Mithril ancillary import used to `skip_cbor_value` this field, so a
/// mithril-bootstrapped node started with no likelihood history at all and took
/// ~20 epochs of 0.9-decay to converge — reporting plausible-but-wrong rankings
/// the whole time with nothing to signal it.
const NON_MYOPIC_CAPTURE: &str = concat!(
    "82a2581c55cf8ff54601445d6cfde29af421492606909808d27f7fa2907b7b399ffa00000000fa43",
    "548690fa439b826cfa43bbd7cafa43d3ea4afa43e712f8fa43f6f8a6fa440245a5fa44083022fa44",
    "0d6d73fa4412204ffa441661eafa441a452afa441dd892fa4421278afa44243b31fa44271aeffa44",
    "29ccdcfa442c560efa442ebacafa4430feb4fa443324e9fa4435301afa4437229cfa4438fe7cfa44",
    "3ac587fa443c7954fa443e1b4efa443facb8fa44412eb4fa4442a246fa4444085bfa444561c8fa44",
    "46af4ffa4447f1a1fa4449295ffa444a571efa444b7b66fa444c96b5fa444da97efa444eb42cfa44",
    "4fb722fa4450b2bdfa4451a752fa44529530fa44537ca2fa44545deffa44553956fa44560f16fa44",
    "56df66fa4457aa7dfa4458708efa445931c8fa4459ee58fa445aa669fa445b5a22fa445c09aafa44",
    "5cb525fa445d5cb4fa445e0078fa445ea090fa445f3d19fa445fd62efa44606beafa4460fe66fa44",
    "618dbafa446219fcfa4462a343fa446329a3fa4463ad31fa44642dfefa4464ac1ffa446527a3fa44",
    "65a09bfa44661719fa44668b2afa4466fcdefa44676c42fa4467d965fa44684453fa4468ad19fa44",
    "6913c3fa4469785cfa4469daf0fa446a3b8afa446a9a33fa446af6f6fa446b51dcfa446baaeefa44",
    "6c0236fa446c57bcfa446cab88fa446cfda2fa446d4e13fa446d9ce1fa446dea13fa446e35b2fa44",
    "6e7fc2fa446ec84cfa446f0f55ff581caf8ada6478a95a98d2e4329b93d1d3905bfd4eab9a28834c",
    "51e833659ffa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000fa00000000",
    "fa00000000fa00000000fa00000000fa00000000fa00000000ff1b00000cb24d4afced",
);

#[test]
fn decode_nonmyopic_matches_the_cardano_node_capture() {
    let data = hex::decode(NON_MYOPIC_CAPTURE).unwrap();
    let (nm, consumed) = super::decode_nonmyopic(&data).unwrap();

    assert_eq!(consumed, data.len(), "must consume the whole record");
    assert_eq!(nm.likelihoods.len(), 2);
    assert_eq!(nm.reward_pot, 13_959_940_472_045);

    let pool_a = dugite_primitives::hash::Hash28::from_bytes(
        hex::decode("55cf8ff54601445d6cfde29af421492606909808d27f7fa2907b7b39")
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let pool_b = dugite_primitives::hash::Hash28::from_bytes(
        hex::decode("af8ada6478a95a98d2e4329b93d1d3905bfd4eab9a28834c51e83365")
            .unwrap()
            .try_into()
            .unwrap(),
    );

    let a = &nm.likelihoods[&pool_a];
    assert_eq!(a.len(), super::LIKELIHOOD_SAMPLE_SIZE);
    // Normalised: the minimum log-weight is exactly 0.
    assert_eq!(a[0], 0.0f32);
    assert_eq!(a[1], 212.525_63f32);
    assert_eq!(a[99], 956.239_56f32);

    // A zero-stake pool: t = 0 ⇒ every log-weight is exactly 0.
    let b = &nm.likelihoods[&pool_b];
    assert_eq!(b.len(), super::LIKELIHOOD_SAMPLE_SIZE);
    assert!(b.iter().all(|&w| w == 0.0));
}

/// A `Likelihood` of the wrong length is REJECTED, not padded or truncated.
///
/// It is a decayed accumulator no later computation can repair, so a
/// wrong-length one means the upstream format moved — and silently accepting it
/// would hand the ledger a record cardano-node could never have produced.
#[test]
fn decode_nonmyopic_rejects_a_short_likelihood() {
    // array(2) [ map(1) { bstr(28) => 9f fa.. fa.. ff }, 0 ]
    let mut v = vec![0x82, 0xa1, 0x58, 0x1c];
    v.extend_from_slice(&[0xAAu8; 28]);
    v.push(0x9f);
    for _ in 0..3 {
        v.extend_from_slice(&[0xfa, 0, 0, 0, 0]);
    }
    v.push(0xff);
    v.push(0x00);

    let err = super::decode_nonmyopic(&v).unwrap_err().to_string();
    assert!(err.contains("100"), "unexpected error: {err}");
}

/// Half (`0xf9`) and double (`0xfb`) floats are rejected — `EncCBOR Float` is
/// `encodeFloat`, which emits `0xfa` unconditionally, so anything else means
/// the format changed rather than that a value happened to be small.
#[test]
fn decode_float32_is_strict_about_the_major_type() {
    assert!(decode_float32(&[0xfa, 0x00, 0x00, 0x00, 0x00]).is_ok());
    assert!(decode_float32(&[0xf9, 0x00, 0x00]).is_err());
    assert!(decode_float32(&[0xfb, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    // truncated
    assert!(decode_float32(&[0xfa, 0x00]).is_err());
}

/// An ImpSpec dump holds the UTxO inline: `map(bytes(34) -> bytes(MemPack TxOut))`,
/// where the key is the LEDGER's own `MemPack TxIn` (`TxId(32) || TxIx(Word16)`),
/// whose index is little-endian (not the consensus-layer big-endian layout of a
/// node's tables file).
#[test]
fn decode_inline_utxo_reads_mempack_txin_keys_little_endian() {
    let mut data = vec![0xa2]; // map(2)
                               // (txid fill byte, on-the-wire TxIx trailer, MemPack TxOut payload)
    for (fill, trailer, payload) in [
        (0x11u8, [0x01u8, 0x00], [0xAAu8, 0xBB]), // LE: index 1
        (0x22, [0x00, 0x01], [0xCC, 0xDD]),       // LE: index 256
    ] {
        data.extend_from_slice(&[0x58, 34]);
        data.extend_from_slice(&[fill; 32]);
        data.extend_from_slice(&trailer);
        data.push(0x42); // bytes(2)
        data.extend_from_slice(&payload);
    }

    let (entries, consumed) = super::decode_inline_utxo(&data).unwrap();
    assert_eq!(consumed, data.len());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].txid, Hash32::from_bytes([0x11; 32]));
    assert_eq!(entries[0].txix, 1);
    assert_eq!(entries[0].txout_mempack, vec![0xAA, 0xBB]);
    assert_eq!(entries[1].txid, Hash32::from_bytes([0x22; 32]));
    assert_eq!(entries[1].txix, 256);
}

/// A key that is not the 34-byte `MemPack TxIn` is an error, not a skipped entry.
#[test]
fn decode_inline_utxo_rejects_a_malformed_key() {
    let mut data = vec![0xa1, 0x58, 33];
    data.extend_from_slice(&[0u8; 33]);
    data.extend_from_slice(&[0x41, 0x00]);
    assert!(super::decode_inline_utxo(&data).is_err());
}

/// Production leaves the UTxO of a node `state` file skipped; only the bare
/// decoders read it inline.
#[test]
fn bare_decoders_require_the_input_to_be_consumed_exactly() {
    assert!(super::decode_bare_ledger_state(&[0x80], Era::Conway).is_err());
    assert!(super::decode_bare_new_epoch_state(&[0x80], Era::Conway).is_err());
}

// ── telescope era ────────────────────────────────────────────────────────────

/// The telescope's length fixes the era whose native-script grammar the snapshot's reference
/// scripts use: Conway (array(7)) has no tag 6, Dijkstra (array(8)) has it.
#[test]
fn telescope_length_names_the_snapshot_era() {
    use super::telescope_era;
    use dugite_primitives::era::Era;
    assert_eq!(telescope_era(1).unwrap(), Era::Byron);
    assert_eq!(telescope_era(6).unwrap(), Era::Babbage);
    assert_eq!(telescope_era(7).unwrap(), Era::Conway);
    assert_eq!(telescope_era(8).unwrap(), Era::Dijkstra);
    // No era past Dijkstra is known, and an empty telescope names none.
    assert!(telescope_era(9).is_err());
    assert!(telescope_era(0).is_err());
}

// ── Pool-owner Sets above lengthThreshold ─────────────────────────────────────
//
// Haskell `encodeSet` (cardano-ledger-binary rev 95b369053fd3,
// `Encoding/Encoder.hs` L479-490) writes `tag(258)` then
// `variableListLenEncoding` (L464-467): a definite array up to
// `lengthThreshold = 23` elements (L442-443), an indefinite `9f .. ff` array
// above. A pool with 24 or more owners is therefore written in the indefinite
// form, and the importer must read it.

/// Lengths of a pool's owners and relays. A transaction of 16 KB has room for 546 owners of 30
/// bytes and for 5,461 relays of 3 bytes, and the limit of 16 KB is a parameter (#2201).
const LIST_SIZES: [usize; 7] = [1, 23, 24, 300, 1_024, 1_025, 5_461];

/// The i-th synthetic owner hash.
fn owner_1441(i: usize) -> [u8; 28] {
    let mut h = [0x3c; 28];
    h[0] = (i >> 8) as u8;
    h[1] = i as u8;
    h
}

/// Haskell `encodeSet` (PV >= 9) over `owners`, built byte by byte.
fn haskell_owner_set_1441(owners: &[[u8; 28]]) -> Vec<u8> {
    let mut out = vec![0xd9, 0x01, 0x02];
    if owners.len() <= 23 {
        out.push(0x80 | owners.len() as u8);
    } else {
        out.push(0x9f);
    }
    for o in owners {
        out.extend_from_slice(&[0x58, 0x1c]);
        out.extend_from_slice(o);
    }
    if owners.len() > 23 {
        out.push(0xff);
    }
    out
}

/// Replace the FIRST one-owner Set (`d9 01 02 81 58 1c <h28>`) in a real
/// fixture with a Set of `n` owners, the original owner first. Returns the new
/// bytes and the expected owner list.
fn splice_owner_set_1441(fixture: &[u8], n: usize) -> (Vec<u8>, Vec<[u8; 28]>) {
    let pat = [0xd9, 0x01, 0x02, 0x81, 0x58, 0x1c];
    let at = fixture
        .windows(pat.len())
        .position(|w| w == pat)
        .expect("fixture has a one-owner Set");
    let original: [u8; 28] = fixture[at + 6..at + 34].try_into().unwrap();
    let mut owners = vec![original];
    owners.extend((1..n).map(owner_1441));
    let mut out = fixture[..at].to_vec();
    out.extend(haskell_owner_set_1441(&owners));
    out.extend_from_slice(&fixture[at + 34..]);
    (out, owners)
}

#[test]
fn certstate_pool_owner_set_of_any_size_imports() {
    let fixture = include_bytes!("../../test_fixtures/preview_certstate_e1259.cbor");
    for n in LIST_SIZES {
        let (data, owners) = splice_owner_set_1441(fixture, n);
        let (cert, consumed) = decode_certstate(&data)
            .unwrap_or_else(|e| panic!("CertState with a {n}-owner pool: {e}"));
        assert_eq!(consumed, data.len(), "{n} owners: not all bytes consumed");
        let got: Vec<_> = cert
            .pstate
            .stake_pools
            .values()
            .filter(|p| p.owners.len() == n && p.owners[0].as_bytes() == &owners[0])
            .map(|p| p.owners.iter().map(|h| *h.as_bytes()).collect::<Vec<_>>())
            .collect();
        assert!(
            got.contains(&owners),
            "{n} owners: no pool carries the spliced owner set"
        );
    }
}

#[test]
fn snapshots_pool_owner_set_of_any_size_imports() {
    let fixture = include_bytes!("../../test_fixtures/preview_snapshots_e1259.cbor");
    for n in LIST_SIZES {
        let (data, owners) = splice_owner_set_1441(fixture, n);
        let (snaps, consumed) = decode_snapshots(&data)
            .unwrap_or_else(|e| panic!("SnapShots with a {n}-owner pool: {e}"));
        assert_eq!(consumed, data.len(), "{n} owners: not all bytes consumed");
        let found = [&snaps.mark, &snaps.set, &snaps.go].iter().any(|s| {
            s.pool_params
                .values()
                .any(|p| p.owners.iter().map(|h| *h.as_bytes()).collect::<Vec<_>>() == owners)
        });
        assert!(found, "{n} owners: no pool carries the spliced owner set");
    }
}

#[test]
fn decode_hash28_set_reads_both_length_forms() {
    for n in [0usize, 23, 24, 300] {
        let owners: Vec<[u8; 28]> = (0..n).map(owner_1441).collect();
        let tagged = haskell_owner_set_1441(&owners);
        // Pre-Conway `encodeSet` (2 <= PV < 9) has no tag; same length rule.
        let untagged = tagged[3..].to_vec();
        for bytes in [tagged, untagged] {
            let (got, consumed) = decode_hash28_set(&bytes).unwrap();
            assert_eq!(consumed, bytes.len(), "{n}: consumed");
            let got: Vec<[u8; 28]> = got.iter().map(|h| *h.as_bytes()).collect();
            assert_eq!(got, owners, "{n}: owners");
        }
    }
    let owners: Vec<[u8; 28]> = (0..30).map(owner_1441).collect();
    let bytes = haskell_owner_set_1441(&owners);
    // A missing break is an error, not a silent truncation.
    assert!(decode_hash28_set(&bytes[..bytes.len() - 1]).is_err());
}

// ── Pool-relay Seqs above lengthThreshold ────────────────────────────────────
//
// `ppRelays` is a `StrictSeq StakePoolRelay` written by `encodeStrictSeq` =
// `encodeSeq` (cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs`
// L512-518; `State/StakePool.hs` L470, L724): `variableListLenEncoding`, so a
// definite array up to 23 relays and `9f .. ff` above.

/// `MultiHostName`: `[2, dns]`.
fn relay_bytes_1486(i: usize) -> Vec<u8> {
    let name = format!("r{i}.example.invalid");
    let mut out = vec![0x82, 0x02, 0x60 | name.len() as u8];
    out.extend_from_slice(name.as_bytes());
    out
}

fn haskell_relay_seq_1486(n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if n <= 23 {
        out.push(0x80 | n as u8);
    } else {
        out.push(0x9f);
    }
    for i in 0..n {
        out.extend(relay_bytes_1486(i));
    }
    if n > 23 {
        out.push(0xff);
    }
    out
}

/// Replace the relay Seq that follows the FIRST one-owner Set in a real
/// fixture with `n` relays. Returns the new bytes and the owner it follows.
fn splice_relay_seq_1486(fixture: &[u8], n: usize) -> (Vec<u8>, [u8; 28]) {
    splice_relays(fixture, &haskell_relay_seq_1486(n))
}

fn splice_relays(fixture: &[u8], relays: &[u8]) -> (Vec<u8>, [u8; 28]) {
    let pat = [0xd9, 0x01, 0x02, 0x81, 0x58, 0x1c];
    let at = fixture
        .windows(pat.len())
        .position(|w| w == pat)
        .expect("fixture has a one-owner Set");
    let owner: [u8; 28] = fixture[at + 6..at + 34].try_into().unwrap();
    let relays_at = at + 34;
    let old_len = skip_cbor_value(&fixture[relays_at..]).expect("relay Seq is well-formed");
    let mut out = fixture[..relays_at].to_vec();
    out.extend_from_slice(relays);
    out.extend_from_slice(&fixture[relays_at + old_len..]);
    (out, owner)
}

#[test]
fn certstate_pool_relay_seq_of_any_size_imports() {
    let fixture = include_bytes!("../../test_fixtures/preview_certstate_e1259.cbor");
    for n in LIST_SIZES {
        let (data, owner) = splice_relay_seq_1486(fixture, n);
        let (cert, consumed) = decode_certstate(&data)
            .unwrap_or_else(|e| panic!("CertState with a {n}-relay pool: {e}"));
        assert_eq!(consumed, data.len(), "{n} relays: not all bytes consumed");
        assert!(
            cert.pstate.stake_pools.values().any(|p| p.owners.len() == 1
                && *p.owners[0].as_bytes() == owner
                && p.relays.len() == n),
            "{n} relays: no pool carries the spliced relay Seq"
        );
    }
}

#[test]
fn snapshots_pool_relay_seq_of_any_size_imports() {
    let fixture = include_bytes!("../../test_fixtures/preview_snapshots_e1259.cbor");
    for n in LIST_SIZES {
        let (data, owner) = splice_relay_seq_1486(fixture, n);
        let (snaps, consumed) = decode_snapshots(&data)
            .unwrap_or_else(|e| panic!("SnapShots with a {n}-relay pool: {e}"));
        assert_eq!(consumed, data.len(), "{n} relays: not all bytes consumed");
        let found = [&snaps.mark, &snaps.set, &snaps.go].iter().any(|s| {
            s.pool_params.values().any(|p| {
                p.owners.len() == 1 && *p.owners[0].as_bytes() == owner && p.relays.len() == n
            })
        });
        assert!(found, "{n} relays: no pool carries the spliced relay Seq");
    }
}

/// Give `relay` as the only one to a pool of a real `CertState`, then to one of real
/// `SnapShots`, and read the relays of all pools with the owner of that pool.
fn read_relay_in_both(relay: &[u8]) -> [Result<Vec<String>, String>; 2] {
    let seq = [&[0x81][..], relay].concat();
    let is =
        |owners: &[Hash28], owner: &[u8; 28]| owners.len() == 1 && owners[0].as_bytes() == owner;
    let certs = include_bytes!("../../test_fixtures/preview_certstate_e1259.cbor");
    let (data, owner) = splice_relays(certs, &seq);
    let registered = decode_certstate(&data).map(|(certs, _)| {
        let pools = certs.pstate.stake_pools.values();
        let pools = pools.filter(|p| is(&p.owners, &owner));
        pools.map(|p| format!("{:?}", p.relays)).collect()
    });
    let snapshots = include_bytes!("../../test_fixtures/preview_snapshots_e1259.cbor");
    let (data, owner) = splice_relays(snapshots, &seq);
    let in_snapshot = decode_snapshots(&data).map(|(snaps, _)| {
        let all = [&snaps.mark, &snaps.set, &snaps.go];
        let pools = all.into_iter().flat_map(|s| s.pool_params.values());
        let pools = pools.filter(|p| is(&p.owners, &owner));
        pools.map(|p| format!("{:?}", p.relays)).collect()
    });
    [
        registered.map_err(|e| e.to_string()),
        in_snapshot.map_err(|e| e.to_string()),
    ]
}

fn both_refuse_the_relay(relay: &[u8], message: &str) {
    let places = ["registered", "snapshot"];
    for (read, place) in read_relay_in_both(relay).into_iter().zip(places) {
        let e = read.expect_err(place);
        assert!(e.contains(message), "{place}, {relay:x?}: {e}");
    }
}

/// The largest port and both addresses arrive as they are, and so does a relay without any.
#[test]
fn a_relay_of_a_pool_keeps_its_port_and_addresses() {
    let ends = [&[0x44, 1, 2, 3, 4, 0x50][..], &[9; 16]].concat();
    let full = [&[0x84, 0x00, 0x19, 0xff, 0xff][..], &ends].concat();
    let nines = [9; 16];
    for (relay, expected) in [
        (
            full,
            format!("[SingleHostAddr(Some(65535), Some([1, 2, 3, 4]), Some({nines:?}))]"),
        ),
        (
            vec![0x84, 0x00, 0xf6, 0xf6, 0xf6],
            "[SingleHostAddr(None, None, None)]".to_string(),
        ),
    ] {
        for read in read_relay_in_both(&relay) {
            let relays = read.expect("the relay is sound");
            assert!(relays.contains(&expected), "{expected}: {relays:?}");
        }
    }
}

/// 65537 is 1 in its lowest 16 bits.
#[test]
fn the_port_of_an_address_relay_is_not_cut() {
    let port = [0x84, 0x00, 0x1a, 0, 1, 0, 1, 0xf6, 0xf6];
    both_refuse_the_relay(&port, "relay port: 65537");
}

#[test]
fn the_port_of_a_name_relay_is_not_cut() {
    let port = [0x83, 0x01, 0x1a, 0, 1, 0, 0, 0x61, b'a'];
    both_refuse_the_relay(&port, "relay port: 65536");
}

#[test]
fn a_relay_ipv4_address_of_another_length_is_refused() {
    for len in [0, 3, 5, 16] {
        let head = [0x84, 0x00, 0xf6, 0x40 | len];
        let relay = [&head[..], &vec![1; len.into()], &[0xf6]].concat();
        both_refuse_the_relay(&relay, &format!("expected 4 bytes, got {len}"));
    }
}

#[test]
fn a_relay_ipv6_address_of_another_length_is_refused() {
    for len in [0, 4, 15, 17] {
        let head = [0x84, 0x00, 0xf6, 0xf6, 0x40 | len];
        let relay = [&head[..], &vec![1; len.into()]].concat();
        both_refuse_the_relay(&relay, &format!("expected 16 bytes, got {len}"));
    }
}

#[test]
fn decode_seq_reads_both_length_forms() {
    let one = |d: &[u8]| -> Result<(u8, usize), crate::error::SerializationError> {
        let (v, n) = decode_uint(d)?;
        Ok((v as u8, n))
    };
    for n in [0usize, 23, 24, 300] {
        let mut bytes = Vec::new();
        if n <= 23 {
            bytes.push(0x80 | n as u8);
        } else {
            bytes.push(0x9f);
        }
        bytes.extend(std::iter::repeat_n(0x07u8, n));
        if n > 23 {
            bytes.push(0xff);
        }
        let (got, consumed) = decode_seq(&bytes, one).unwrap();
        assert_eq!(consumed, bytes.len(), "{n}: consumed");
        assert_eq!(got, vec![7u8; n], "{n}: elements");
    }
    // More entries declared than there are, or could be in the input.
    let mut bytes = vec![0x98, 30];
    bytes.extend(std::iter::repeat_n(0x07u8, 29));
    assert!(decode_seq(&bytes, one).is_err());
    assert!(decode_seq(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], one).is_err());
    // A missing break is an error, not a silent truncation.
    assert!(decode_seq(&[0x9f, 0x07, 0x07], one).is_err());
}

/// `StakePoolSnapShot` carries `spssSelfDelegatedOwners` [2] and
/// `spssNumDelegators` [8] (cardano-ledger rev 95b369053fd3,
/// `State/SnapShots.hs` L280-294 `EncCBOR`): they come from the pool's
/// UNFILTERED delegator set, so a pool whose only delegator holds nothing has
/// `numDelegators` 1 with no entry in the ActiveStake map. Both must survive
/// the decode.
#[test]
fn snapshot_pool_with_delegators_but_no_stake_keeps_its_delegator_facts() {
    let owner = [0xA3u8; 28];
    let pool_id = [0x92u8; 28];
    let mut pool: Vec<u8> = vec![0x8a]; // array(10)
    pool.push(0x00); // [0] spssStake
    pool.extend([0xd8, 0x1e, 0x82, 0x00, 0x01]); // [1] stakeRatio 0/1
    pool.extend([0xd9, 0x01, 0x02, 0x81, 0x58, 0x1c]); // [2] set, 1 owner
    pool.extend(owner);
    pool.push(0x05); // [3] selfDelegatedOwnersStake, not checked by the decoder
    pool.extend([0x58, 0x20]); // [4] vrf
    pool.extend([0x83u8; 32]);
    pool.push(0x00); // [5] pledge
    pool.push(0x00); // [6] cost
    pool.extend([0xd8, 0x1e, 0x82, 0x01, 0x18, 0x64]); // [7] margin 1/100
    pool.push(0x01); // [8] numDelegators = 1
    pool.extend([0x82, 0x00, 0x58, 0x1c]); // [9] accountId (key credential)
    pool.extend([0xBBu8; 28]);

    let mut snap: Vec<u8> = vec![0x82, 0xa0, 0xa1, 0x58, 0x1c]; // empty ActiveStake, 1 pool
    snap.extend(pool_id);
    snap.extend(&pool);

    let mut data: Vec<u8> = vec![0x84];
    for _ in 0..3 {
        data.extend(&snap);
    }
    data.push(0x00); // fee

    let (snaps, consumed) = decode_snapshots(&data).unwrap();
    assert_eq!(consumed, data.len());
    for s in [&snaps.mark, &snaps.set, &snaps.go] {
        assert!(s.stake.is_empty() && s.delegations.is_empty());
        let p = s
            .pool_params
            .get(&dugite_primitives::hash::Hash28::from_bytes(pool_id))
            .unwrap();
        assert_eq!(p.num_delegators, Some(1));
        assert_eq!(
            p.self_delegated_owners,
            vec![dugite_primitives::hash::Hash28::from_bytes(owner)]
        );
        assert_eq!(p.self_delegated_owners_stake, Some(5));
    }
}

/// Three snapshots with one pool of the older layout (`StakePoolParams`, cardano-node up to
/// 10.6.2), which says it has `fields` fields, with `extra` after the nine.
fn legacy_pool_snapshots(fields: u8, reward_account: &[u8], extra: &[u8]) -> Vec<u8> {
    let mut snap: Vec<u8> = vec![0x83, 0xa0, 0xa0, 0xa1, 0x58, 0x1c]; // no stake, 1 pool
    snap.extend([0x92u8; 28]);
    snap.push(0x80 | fields);
    snap.extend([0x58, 0x1c]); // [0] pool id
    snap.extend([0x92u8; 28]);
    snap.extend([0x58, 0x20]); // [1] vrf
    snap.extend([0x83u8; 32]);
    snap.extend([0x01, 0x02]); // [2] pledge, [3] cost
    snap.extend([0xd8, 0x1e, 0x82, 0x01, 0x02]); // [4] margin 1/2
    snap.extend(crate::cbor::encode_bytes(reward_account)); // [5]
    snap.extend([0x80, 0x80, 0xf6]); // [6] owners, [7] relays, [8] metadata
    snap.extend(extra);
    let mut data: Vec<u8> = vec![0x84];
    data.extend([&snap[..]; 3].concat());
    data.push(0x00); // fee
    data
}

/// An entry of the older layout has nine fields. One with a tenth is refused, not taken
/// without it.
#[test]
fn a_legacy_snapshot_pool_with_an_unknown_field_is_refused() {
    let nine = legacy_pool_snapshots(9, &[0xe0; 29], &[]);
    let (snaps, consumed) = decode_snapshots(&nine).expect("nine fields import");
    assert_eq!((snaps.mark.pool_params.len(), consumed), (1, nine.len()));

    let error = decode_snapshots(&legacy_pool_snapshots(10, &[0xe0; 29], &[0x07]))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("SnapShotPool: expected array(9), got array(10)"),
        "{error}"
    );
}

/// The older layout has a raw reward address, held to the same rule as everywhere else.
#[test]
fn a_legacy_snapshot_pool_with_a_wrong_reward_address_is_refused() {
    for header in [0xe0, 0xe1, 0xf0, 0xf1] {
        let data = legacy_pool_snapshots(9, &[header; 29], &[]);
        let (snaps, _) = decode_snapshots(&data).expect("a reward address imports");
        let pool = snaps.go.pool_params.values().next().unwrap();
        let address = super::HaskellRewardAccount::Address(vec![header; 29]);
        assert_eq!(pool.reward_account, address);
    }
    for wrong in [&[][..], &[0xe0; 28], &[0xe0; 30], &[0x61; 29], &[0xe2; 29]] {
        let error = decode_snapshots(&legacy_pool_snapshots(9, wrong, &[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("SnapShotPool[5]"), "{wrong:x?}: {error}");
    }
}

/// `StakePoolSnapShot` at cardano-node 11.2.x is `array(11)`: `spssBlsKey ::
/// StrictMaybe BlsKeyState` sits between `spssVrf` and `spssPledge`
/// (`State/SnapShots.hs` L280-294, cardano-ledger rev 95b369053fd3; the field came
/// in with cardano-ledger-core 1.22.0.0, which cardano-api 11.11 and 11.12 require).
/// The same release wrapped the three snapshots (`MarkSnapShot` array(3),
/// `SetSnapShot` array(2), `GoSnapShot` array(1)), so the 11.2.x cases here are
/// built WRAPPED, as a real 11.2.2 state is (see the real-capture test below); the
/// 11.0.1 case is three bare snapshots with `array(10)` pools. `SNothing` = `0x80`,
/// `SJust x` = `0x81 <x>` (`encodeStrictMaybe`). Every field after the key must be
/// read from the right offset.
#[test]
fn snapshot_pool_decodes_the_11_0_1_and_11_2_x_layouts() {
    let pool_id = [0x92u8; 28];
    let build = |len: u8, bls: Option<Vec<u8>>, wrapped: bool| -> Vec<u8> {
        let mut pool: Vec<u8> = vec![0x80 | len];
        pool.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]); // [0] stake 1_000_000
        pool.extend([0xd8, 0x1e, 0x82, 0x01, 0x02]); // [1] stakeRatio 1/2
        pool.extend([0xd9, 0x01, 0x02, 0x80]); // [2] owners {}
        pool.push(0x00); // [3] selfDelegatedOwnersStake
        pool.extend([0x58, 0x20]); // [4] vrf
        pool.extend([0x83u8; 32]);
        if let Some(b) = bls {
            pool.extend(b); // [5] spssBlsKey (11.2.x only)
        }
        pool.extend([0x19, 0x03, 0xe8]); // pledge 1000
        pool.extend([0x1a, 0x00, 0x05, 0x30, 0x20]); // cost 340000
        pool.extend([0xd8, 0x1e, 0x82, 0x03, 0x14]); // margin 3/20
        pool.push(0x07); // numDelegators 7
        pool.extend([0x82, 0x00, 0x58, 0x1c]); // accountId (key)
        pool.extend([0xBBu8; 28]);
        let mut snap: Vec<u8> = vec![0x82, 0xa0, 0xa1, 0x58, 0x1c];
        snap.extend(pool_id);
        snap.extend(&pool);
        let mut data: Vec<u8> = vec![0x84];
        if wrapped {
            data.push(0x83); // MarkSnapShot [snap, msEpochNo 4, msLeiosCommitteeSize 0]
            data.extend(&snap);
            data.extend([0x04, 0x00]);
            data.push(0x82); // SetSnapShot [snap, LeiosCommittee {}]
            data.extend(&snap);
            data.push(0x80);
            data.push(0x81); // GoSnapShot [snap]
            data.extend(&snap);
        } else {
            for _ in 0..3 {
                data.extend(&snap);
            }
        }
        data.push(0x00);
        data
    };
    // `BlsKeyState`: the uncompressed key and the epoch it was registered in.
    let mut some_key = vec![0x81, 0x82, 0x58, 0xc0];
    some_key.extend([0x11u8; 192]);
    some_key.push(0x0a);

    for (name, data) in [
        ("11.0.1 bare, array(10)", build(10, None, false)),
        (
            "11.2.x wrapped, array(11), SNothing",
            build(11, Some(vec![0x80]), true),
        ),
    ] {
        let (snaps, consumed) = decode_snapshots(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(consumed, data.len(), "{name}");
        for s in [&snaps.mark, &snaps.set, &snaps.go] {
            let p = s
                .pool_params
                .get(&dugite_primitives::hash::Hash28::from_bytes(pool_id))
                .unwrap();
            assert_eq!(p.vrf_hash.as_bytes(), &[0x83u8; 32], "{name}");
            assert_eq!((p.pledge, p.cost), (1000, 340_000), "{name}");
            assert_eq!((p.margin_num, p.margin_den), (3, 20), "{name}");
            assert_eq!(p.num_delegators, Some(7), "{name}");
            let account = super::HaskellRewardAccount::Id {
                script: false,
                hash: dugite_primitives::hash::Hash28::from_bytes([0xBB; 28]),
            };
            assert_eq!(p.reward_account, account, "{name}");
        }
    }

    // A registered key.
    let (snaps, _) = decode_snapshots(&build(11, Some(some_key.clone()), true)).unwrap();
    for s in [&snaps.mark, &snaps.set, &snaps.go] {
        let p = s.pool_params.values().next().unwrap();
        let key = super::HaskellBlsKey::State {
            public_key: vec![0x11; 192],
            registered_in: dugite_primitives::time::EpochNo(10),
        };
        assert_eq!(p.bls_key, Some(key));
        assert_eq!((p.pledge, p.cost), (1000, 340_000));
    }
    // A key of another length is none.
    let mut short = vec![0x81, 0x82, 0x58, 0x60];
    short.extend([0x11u8; 96]);
    short.push(0x0a);
    assert!(decode_snapshots(&build(11, Some(short), true)).is_err());
    // A StrictMaybe of length 2 is not a StrictMaybe.
    let mut two = some_key.clone();
    two[0] = 0x82;
    assert!(decode_snapshots(&build(11, Some(two), true)).is_err());

    // A pool array(12) is neither layout.
    let mut bad = build(11, Some(vec![0x80]), true);
    // `84 83 82 a0 a1 58 1c <28 bytes>` precede the first pool header.
    let header = 1 + 1 + 1 + 1 + 1 + 2 + 28;
    assert_eq!(bad[header], 0x8b);
    bad[header] = 0x8c;
    assert!(decode_snapshots(&bad).is_err());

    // The wrapper lengths are fixed: Mark 3, Set 2, Go 1.
    let mut bad = build(11, Some(vec![0x80]), true);
    assert_eq!(bad[1], 0x83);
    bad[1] = 0x82; // a Mark wrapper of length 2
    assert!(decode_snapshots(&bad).is_err(), "Mark must be array(3)");

    // msLeiosCommitteeSize is a Word16.
    let mut data = build(11, Some(vec![0x80]), true);
    let at = data.windows(2).position(|w| w == [0x04, 0x00]).unwrap();
    data.splice(at + 1..at + 2, [0x1a, 0x00, 0x01, 0x00, 0x00]);
    assert!(decode_snapshots(&data).is_err(), "65536 is not a Word16");
}

/// What Dijkstra adds to the snapshots (cardano-ledger-core 12.0.1 `State/SnapShots.hs`): the
/// size of the committee and the age limit in the mark, and the committee beside the set. Before
/// Dijkstra they are 0 and empty, and cardano-node 11.2.x has no age limit.
#[test]
fn a_leios_committee_is_decoded() {
    let snap: &[u8] = &[0x82, 0xa0, 0xa0]; // an empty SnapShot
    let build = |mark_rest: &[u8], committee: &[u8]| -> Vec<u8> {
        let mut d = vec![0x84, 0x81 + mark_rest.len() as u8];
        d.extend(snap);
        d.extend(mark_rest);
        d.push(0x82);
        d.extend(snap);
        d.extend(committee); // ssLeiosCommittee
        d.push(0x81);
        d.extend(snap);
        d.push(0x00); // fee
        d
    };
    let of = |data: &[u8]| {
        let (s, n) = decode_snapshots(data).unwrap();
        assert_eq!(n, data.len());
        (
            s.mark_epoch.unwrap().0,
            s.mark_leios_committee_size,
            s.mark_leios_max_key_age,
            s.set_leios_committee,
        )
    };
    assert_eq!(of(&build(&[4, 0], &[0x80])), (4, 0, 0, vec![]));
    assert_eq!(of(&build(&[4, 5, 6], &[0x80])), (4, 5, 6, vec![]));

    // A seat with a key and one without.
    let mut committee = vec![0x82, 0x82, 0xd8, 0x1e, 0x82, 1, 2, 0x81, 0x58, 0xc0];
    committee.extend([0x11; 192]);
    committee.extend([0x82, 0xd8, 0x1e, 0x82, 1, 3, 0x80]);
    let seat = |weight, public_key| super::types::HaskellLeiosSeat { weight, public_key };
    assert_eq!(
        of(&build(&[4, 5, 6], &committee)).3,
        vec![seat((1, 2), Some(vec![0x11; 192])), seat((1, 3), None)]
    );
    // Not an array, and a seat that is none.
    assert!(decode_snapshots(&build(&[4, 5, 6], &[0xa0])).is_err());
    assert!(decode_snapshots(&build(&[4, 5, 6], &[0x81, 0x00])).is_err());
}

/// A real cardano-node 11.2.2 `NewEpochState`, captured from its own N2C socket
/// (`cardano-cli query ledger-state`, `tag(24)` payload of the reply, through a
/// byte-teeing relay) on a one-pool devnet at epoch 4: 20 stake delegators, all on
/// the one pool, so the mark, set and go snapshots each hold that pool. Nothing in
/// it was written by hand. See `tests/fixtures/README-cardano-node-11.2.2.md`.
const CARDANO_NODE_11_2_2_NEW_EPOCH_STATE: &[u8] =
    include_bytes!("../../tests/fixtures/cardano_node_11_2_2_devnet_epoch4_new_epoch_state.cbor");

/// At the 11.2.x pin `SnapShots` is `array(4)[Mark, Set, Go, fee]` with the three
/// snapshots WRAPPED: `MarkSnapShot = array(3)[SnapShot, msEpochNo,
/// msLeiosCommitteeSize]`, `SetSnapShot = array(2)[SnapShot, LeiosCommittee]`,
/// `GoSnapShot = array(1)[SnapShot]` (cardano-ledger 95b369053fd3
/// `State/SnapShots.hs` L397-407, L439-447, L479-483, L543-550). The importer used
/// to read three bare `SnapShot`s and refused a real 11.2.x state.
#[test]
fn a_real_cardano_node_11_2_2_new_epoch_state_decodes_with_its_wrapped_snapshots() {
    let (nes, _utxo) =
        super::decode_bare_new_epoch_state(CARDANO_NODE_11_2_2_NEW_EPOCH_STATE, Era::Conway)
            .unwrap_or_else(|e| panic!("a real 11.2.2 state must import: {e}"));
    for (name, s) in [
        ("mark", &nes.snapshots.mark),
        ("set", &nes.snapshots.set),
        ("go", &nes.snapshots.go),
    ] {
        assert_eq!(s.stake.len(), 20, "{name}: 20 delegators with stake");
        assert_eq!(s.delegations.len(), 20, "{name}");
        assert_eq!(s.pool_params.len(), 1, "{name}: one pool");
        let p = s.pool_params.values().next().unwrap();
        assert_eq!(p.num_delegators, Some(20), "{name}");
        assert_eq!((p.pledge, p.cost), (0, 0), "{name}");
        assert_eq!((p.margin_num, p.margin_den), (0, 1), "{name}");
        assert!(
            matches!(p.reward_account, super::HaskellRewardAccount::Id { .. }),
            "{name}"
        );
    }
    assert_eq!(nes.snapshots.fee, 0);
}

// ── cgsDRepPulsingState: typed decode of a real `DRComplete` ────────────────

/// The pulser of real preview epoch-1259 bytes decodes whole: every byte of
/// the raw blob is consumed by the typed decoder, and the structure it yields
/// agrees with the rest of the same snapshot.
#[test]
fn drep_pulsing_state_decodes_real_preview_bytes() {
    let data = include_bytes!("../../test_fixtures/preview_govstate_e1259.cbor");
    let (gov, _) = decode_govstate(data, Era::Conway).unwrap();
    let p = gov
        .drep_pulsing
        .as_ref()
        .expect("decode_govstate always decodes the pulser");
    // The raw capture and the typed decode describe the same bytes.
    let (again, consumed) =
        super::govstate::decode_drep_pulsing_state(&gov.drep_pulsing_raw, Era::Conway).unwrap();
    assert_eq!(consumed, gov.drep_pulsing_raw.len());
    assert_eq!(again.ps_proposals.len(), p.ps_proposals.len());
    // A live testnet has registered DReps and pools in the frozen registries.
    assert!(!p.ps_drep_state.is_empty(), "psDRepState is empty");
    assert!(!p.ps_pool_distr.is_empty(), "psPoolDistr is empty");
    // The pulser's RatifyState carries the same committee the GovState does:
    // both are the committee at the last boundary.
    let top = decode_committee(gov.committee_raw.as_ref().unwrap())
        .unwrap()
        .0;
    let ens = p
        .rs_enact_state
        .committee
        .as_ref()
        .expect("preview has an elected committee");
    assert_eq!(ens.members.len(), top.members.len());
    assert_eq!(p.rs_enact_state.cur_pparams.min_fee_a, 44);
    eprintln!(
        "pulser: proposals={} drep_distr={} drep_state={} pool_distr={} enacted={} expired={} delayed={} treasury={} withdrawals={}",
        p.ps_proposals.len(),
        p.ps_drep_distr.len(),
        p.ps_drep_state.len(),
        p.ps_pool_distr.len(),
        p.rs_enacted.len(),
        p.rs_expired.len(),
        p.rs_delayed,
        p.rs_enact_state.treasury,
        p.rs_enact_state.withdrawals.len()
    );
}

/// The pulser of a real cardano-node 11.2.2 `NewEpochState` decodes too, and
/// its frozen enact state is the one the pulser was seeded with.
#[test]
fn drep_pulsing_state_decodes_a_real_cardano_node_11_2_2_state() {
    let (nes, _utxo) =
        super::decode_bare_new_epoch_state(CARDANO_NODE_11_2_2_NEW_EPOCH_STATE, Era::Conway)
            .unwrap();
    let p = nes.gov_state.drep_pulsing.as_ref().expect("pulser decoded");
    eprintln!(
        "11.2.2 pulser: treasury(ens)={} treasury(nes)={} proposals={} enacted={} committee={}",
        p.rs_enact_state.treasury,
        nes.treasury,
        p.ps_proposals.len(),
        p.rs_enacted.len(),
        p.rs_enact_state.committee.is_some()
    );
    assert_eq!(
        p.rs_enact_state.cur_pparams.min_fee_a,
        nes.cur_pparams.min_fee_a
    );
}

// ── shelleyAfterVoting ───────────────────────────────────────────────────────

/// A `state` file around the two captures in the tree, a whole `NewEpochState` and a
/// whole `PraosState`, with `after_voting` as its `ShelleyTransition`.
fn state_file_with(after_voting: &[u8]) -> Vec<u8> {
    state_file_of(after_voting, [&[0x84, 0, 0, 0, 0]; 7])
}

/// The same, with the start bounds of the eras from Byron to Conway.
fn state_file_of(after_voting: &[u8], starts: [&[u8]; 7]) -> Vec<u8> {
    let telescope = |current: &[u8]| {
        let mut out = vec![0x87];
        for start in &starts[..6] {
            out.push(0x82); // [start_bound, end_bound]
            out.extend(*start);
            out.push(0x80); // not read
        }
        out.push(0x82); // [start_bound, current state]
        out.extend(starts[6]);
        out.extend(current);
        out
    };
    let ledger = [
        &[0x82, 0x02, 0x83][..],             // version 2, ShelleyLedgerState
        &[0x81, 0x83, 0x18, 0x64, 0x07][..], // At [slot 100, block 7, hash]
        &[0x58, 0x20][..],
        &[0xab; 32][..],
        CARDANO_NODE_11_2_2_NEW_EPOCH_STATE,
        after_voting,
    ]
    .concat();
    let praos = include_bytes!("../../test_fixtures/preview_praos_e1259.cbor");
    [
        &[0x82, 0x01, 0x82][..], // version 1, ExtLedgerState
        &telescope(&ledger),
        &[0x82, 0x80][..], // [AnnTip, ChainDepState]
        &telescope(praos),
    ]
    .concat()
}

/// `shelleyAfterVoting` of the file is the count of the import, 0 included, and a
/// file without a readable one is refused: a count that is too low would make us
/// refuse the next hard fork.
#[test]
fn a_state_file_gives_its_count_of_blocks_after_the_voting_deadline() {
    for (bytes, count) in [
        (&[0x00][..], 0),
        (&[0x18, 0x25][..], 37),
        (&[0x1a, 0xff, 0xff, 0xff, 0xff][..], u32::MAX),
    ] {
        let state = decode_state_file(&state_file_with(bytes)).expect("decodes");
        assert_eq!(state.blocks_after_voting, Some(count));
        assert_eq!((state.tip_slot, state.tip_block_no), (SlotNo(100), 7));
    }
    for bad in [
        &[0x1b, 0, 0, 0, 1, 0, 0, 0, 0][..], // beyond a Word32
        &[0xf6][..],                         // null
        &[0x80][..],
    ] {
        assert!(decode_state_file(&state_file_with(bad)).is_err());
    }
}

// ── ExtLedgerState as ouroboros-consensus writes it ─────────────────────────

/// The `state` file with upstream's golden `ExtLedgerState` of `era`
/// (`tests/fixtures/consensus-golden-disk/README.md`).
macro_rules! golden_state_file {
    ($era:literal) => {{
        let golden: &[u8] = include_bytes!(concat!(
            "../../tests/fixtures/consensus-golden-disk/ExtLedgerState_",
            $era
        ));
        [&[0x82, 0x01], golden].concat()
    }};
}

fn golden_state_files() -> [(&'static str, Vec<u8>); 8] {
    [
        ("Byron", golden_state_file!("Byron")),
        ("Shelley", golden_state_file!("Shelley")),
        ("Allegra", golden_state_file!("Allegra")),
        ("Mary", golden_state_file!("Mary")),
        ("Alonzo", golden_state_file!("Alonzo")),
        ("Babbage", golden_state_file!("Babbage")),
        ("Conway", golden_state_file!("Conway")),
        ("Dijkstra", golden_state_file!("Dijkstra")),
    ]
}

/// The last part of a golden: a resolver without contexts, and no certificate.
const GOLDEN_PERAS: [u8; 6] = [0x82, 0x83, 0x01, 0x80, 0x80, 0x80];

/// The Conway golden has the three parts of ouroboros-consensus 5.5, with its tip
/// `[9, 3, 03170a2e...]` and epoch 0.
#[test]
fn the_conway_golden_of_ouroboros_consensus_decodes() {
    let state = decode_state_file(&golden_state_file!("Conway")).unwrap();
    assert_eq!((state.tip_slot.0, state.tip_block_no), (9, 3));
    assert_eq!(
        state.tip_hash.to_hex(),
        "03170a2e7597b7b7e3d84c05391d139a62b157e78786d8c082f29dcf4c111314"
    );
    use dugite_primitives::era::Era::*;
    assert_eq!(state.era, Conway);
    let starts = [
        (Shelley, 10),
        (Allegra, 20),
        (Mary, 30),
        (Alonzo, 40),
        (Babbage, 50),
        (Conway, 60),
    ];
    assert_eq!(
        state.era_starts,
        starts.map(|(era, epoch)| (era, EpochNo(epoch)))
    );
}

/// The same goldens of cardano-node 12.0.1, whose state files are of version 3.
#[test]
fn the_goldens_of_cardano_node_12_0_1_decode() {
    use dugite_primitives::era::Era::*;
    let conway: &[u8] =
        include_bytes!("../../tests/fixtures/consensus-golden-disk-12.0.1/ExtLedgerState_Conway");
    let dijkstra: &[u8] =
        include_bytes!("../../tests/fixtures/consensus-golden-disk-12.0.1/ExtLedgerState_Dijkstra");
    for (era, golden) in [(Conway, conway), (Dijkstra, dijkstra)] {
        let state = decode_state_file(&[&[0x82, 0x03], golden].concat())
            .unwrap_or_else(|e| panic!("{era:?}: {e}"));
        assert_eq!(state.era, era);
        assert_eq!((state.tip_slot.0, state.tip_block_no), (9, 3));
        assert!(state.last_tick_slot.is_some());
        assert_eq!(
            state.praos_state.leios_announcement.is_some(),
            era == Dijkstra
        );
        assert_eq!(
            state.new_epoch_state.cur_pparams.dijkstra.is_some(),
            era == Dijkstra
        );
        // Each version with the bytes of the other.
        assert!(decode_state_file(&[&[0x82, 0x01], golden].concat()).is_err());
    }
}

/// The golden has a UTxO entry in the state itself, which cardano-node reads and does not
/// use. A file that a node wrote has none, like the capture.
#[test]
fn utxo_entries_in_the_state_file_itself_are_counted() {
    for (file, entries) in [
        (golden_state_file!("Conway"), 1),
        (state_file_with(&[0]), 0),
    ] {
        let state = decode_state_file(&file).unwrap();
        assert_eq!(state.new_epoch_state.skipped_utxo_entries, entries);
    }
}

/// A bound has three or four parts, its time can be a bignum, and several eras can start in
/// one epoch. An era that starts before its predecessor is refused, and so is a bound of
/// another shape: a wrong era of an epoch would make us refuse honest headers.
#[test]
fn a_state_file_gives_the_first_epoch_of_every_era() {
    let genesis: &[u8] = &[0x84, 0, 0, 0, 0];
    let three: &[u8] = &[0x83, 0, 0x18, 100, 2];
    let bignum: &[u8] = &[
        0x84, 0xc2, 0x49, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0x19, 1, 0, 0x18, 0x20, 9,
    ];
    let file = |alonzo, babbage, conway| {
        state_file_of(
            &[0],
            [genesis, genesis, genesis, genesis, alonzo, babbage, conway],
        )
    };
    let epochs = |data: &[u8]| {
        let starts = decode_state_file(data).map(|state| state.era_starts);
        starts.map(|s| s.iter().map(|(_, epoch)| epoch.0).collect::<Vec<_>>())
    };
    assert_eq!(
        epochs(&file(three, three, bignum)).unwrap(),
        [0, 0, 0, 2, 2, 32]
    );
    assert_eq!(epochs(&file(genesis, genesis, genesis)).unwrap(), [0; 6]);

    let error = epochs(&file(three, bignum, three)).unwrap_err().to_string();
    assert!(error.contains("not in ascending order"), "{error}");
    for bad in [
        &[0x80][..],
        &[0x82, 0, 0],
        &[0x85, 0, 0, 0, 0, 0],
        &[0x83, 0, 0, 0x20], // epoch -1
        &[0x83, 0, 0, 0xf6],
        &[0xf6],
    ] {
        assert!(epochs(&file(genesis, bad, bignum)).is_err(), "{bad:02x?}");
        assert!(epochs(&file(genesis, genesis, bad)).is_err(), "{bad:02x?}");
    }
}

/// Any other era, older or newer, is refused by its name.
#[test]
fn a_golden_of_an_era_other_than_conway_is_refused_by_name() {
    for (era, data) in golden_state_files()
        .iter()
        .filter(|(era, _)| *era != "Conway")
    {
        let error = decode_state_file(data).unwrap_err().to_string();
        assert!(error.contains(&format!("the {era} era")), "{era}: {error}");
    }
}

/// `decodeExtLedgerState` takes two or three parts, and the file must end after them.
#[test]
fn a_state_file_has_two_or_three_parts_and_nothing_after_them() {
    let three = golden_state_file!("Conway");
    assert_eq!(three[..3], [0x82, 0x01, 0x83]);
    let body = three[3..].strip_suffix(&GOLDEN_PERAS).expect("Peras last");
    let file = |parts: u8, tail: &[u8]| [&[0x82, 0x01, 0x80 | parts], body, tail].concat();
    assert_eq!(file(3, &GOLDEN_PERAS), three);

    let refused = |data: Vec<u8>, reason: &str| {
        let error = decode_state_file(&data).unwrap_err().to_string();
        assert!(error.contains(reason), "expected {reason:?}: {error}");
    };
    decode_state_file(&file(2, &[])).expect("two parts, as cardano-node 11.1 writes");
    refused(file(1, &[]), "expected array(2|3), got array(1)");
    refused(
        file(4, &[&GOLDEN_PERAS[..], &[0x80]].concat()),
        "expected array(2|3), got array(4)",
    );
    refused(file(2, &GOLDEN_PERAS), "6 bytes after the ExtLedgerState");
    refused(
        file(3, &[&GOLDEN_PERAS[..], &[0x00]].concat()),
        "1 bytes after the ExtLedgerState",
    );
    assert!(decode_state_file(&file(3, &[])).is_err());
}

/// The third part must be a `PerasState`.
#[test]
fn a_peras_state_of_another_shape_is_refused() {
    let whole = |peras: &[u8]| super::check_peras_state(peras).ok() == Some(peras.len());
    assert!(whole(&GOLDEN_PERAS));
    // Contexts for this epoch and the last, and a certificate's round.
    assert!(whole(&[
        0x82, 0x83, 0x01, 0x81, 0x83, 1, 2, 3, 0x81, 0x83, 0, 0, 3, 0x81, 7
    ]));
    // `PerasEpochContextResolverError "no"`.
    assert!(whole(&[0x82, 0x82, 0x00, 0x42, b'n', b'o', 0x80]));
    for other in [
        &[0x80][..],
        &[0x83, 0x83, 0x01, 0x80, 0x80, 0x80, 0x80],
        &[0x82, 0x83, 0x00, 0x80, 0x80, 0x80],
        &[0x82, 0x82, 0x01, 0x80, 0x80],
        &[0x82, 0x83, 0x02, 0x80, 0x80, 0x80],
        &[0x82, 0x83, 0x01, 0x80, 0x82, 1, 2, 0x80],
        &[0x82, 0x83, 0x01, 0x80, 0x80, 0x01],
    ] {
        assert!(super::check_peras_state(other).is_err(), "{other:02x?}");
    }
}

/// A golden cut short at any byte is refused, and nothing panics. Whole, only Conway decodes.
#[test]
fn no_golden_and_no_part_of_one_panics() {
    for (era, data) in golden_state_files() {
        for end in 0..data.len() {
            assert!(decode_state_file(&data[..end]).is_err(), "{era} to {end}");
        }
        let whole = decode_state_file(&data).map(|state| state.era);
        assert_eq!(whole.is_ok(), era == "Conway", "{era}: {whole:?}");
    }
}
