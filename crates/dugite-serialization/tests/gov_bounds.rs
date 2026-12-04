//! Type bounds inside governance actions: `Word16` / `Word32` protocol-parameter fields, the
//! governance action index, the protocol version of a hard-fork initiation, driven through
//! `decode_transaction` (a proposal in a Conway or Dijkstra body).
//!
//! Haskell (cardano-ledger `95b369053fd3`): `DecCBOR Word16` / `Word32` are cborg's range-checked
//! `decodeWord16` / `decodeWord32` (`DecCBOR.hs:166-179`); `GovActionIx` is a `Word16`
//! (`Governance/Procedures.hs:160-171`); `EpochInterval` is `Word32` (`DecCBOR.hs:679`); the
//! Conway `PParamsUpdate` fields have the types of `Conway/PParams.hs:649-710`; a `ProtVer` is a
//! `Version` (at most 13) and a `Word32` minor (`BaseTypes.hs:211-244`).

use dugite_serialization::decode_transaction;

const ALONZO: u16 = 4;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

fn head(major: u8, n: usize) -> Vec<u8> {
    if n < 24 {
        vec![major << 5 | n as u8]
    } else if n < 256 {
        vec![major << 5 | 24, n as u8]
    } else {
        vec![major << 5 | 25, (n >> 8) as u8, n as u8]
    }
}

fn bytes(content: &[u8]) -> Vec<u8> {
    let mut v = head(2, content.len());
    v.extend_from_slice(content);
    v
}

fn uint(n: u64) -> Vec<u8> {
    if n < 24 {
        vec![n as u8]
    } else if n < 256 {
        vec![0x18, n as u8]
    } else if n < 65536 {
        vec![0x19, (n >> 8) as u8, n as u8]
    } else if n <= u64::from(u32::MAX) {
        let mut v = vec![0x1a];
        v.extend((n as u32).to_be_bytes());
        v
    } else {
        let mut v = vec![0x1b];
        v.extend(n.to_be_bytes());
        v
    }
}

/// What a case varies.
struct Case {
    era: u16,
    tx_index: u64,
    /// The raw CBOR of the certificate array (key 4), or none.
    certs: Option<Vec<u8>>,
    vkey: Vec<u8>,
    signature: Vec<u8>,
    bootstrap: Option<[Vec<u8>; 4]>,
    /// Extra body entries: (key, raw CBOR value).
    extra: Vec<(u8, Vec<u8>)>,
}

impl Case {
    fn new(era: u16) -> Self {
        Case {
            era,
            tx_index: 0,
            certs: None,
            vkey: vec![0x41; 32],
            signature: vec![0x42; 64],
            bootstrap: None,
            extra: Vec::new(),
        }
    }

    fn cbor(&self) -> Vec<u8> {
        let mut body = vec![0u8];
        let mut entries = 0u8;
        // 0: inputs [[txid, index]]
        body.extend([0x00, 0x81, 0x82]);
        body.extend(bytes(&[0x01; 32]));
        body.extend(uint(self.tx_index));
        entries += 1;
        // 1: outputs [[address, coin]]
        let mut addr = vec![0x61];
        addr.extend([0x11u8; 28]);
        body.push(0x01);
        body.extend([0x81, 0x82]);
        body.extend(bytes(&addr));
        body.extend(uint(3_000_000));
        entries += 1;
        // 2: fee
        body.push(0x02);
        body.extend(uint(200_000));
        entries += 1;
        if self.era <= 3 {
            body.push(0x03);
            body.extend(uint(1_000_000));
            entries += 1;
        }
        if let Some(c) = &self.certs {
            body.push(0x04);
            body.extend(c);
            entries += 1;
        }
        for (k, v) in &self.extra {
            body.extend(uint(u64::from(*k)));
            body.extend(v);
            entries += 1;
        }
        body[0] = 0xa0 | entries;

        let mut ws = vec![0xa1, 0x00, 0x81, 0x82];
        ws.extend(bytes(&self.vkey));
        ws.extend(bytes(&self.signature));
        if let Some([vk, sig, cc, attrs]) = &self.bootstrap {
            ws[0] = 0xa2;
            ws.extend([0x02, 0x81, 0x84]);
            ws.extend(bytes(vk));
            ws.extend(bytes(sig));
            ws.extend(bytes(cc));
            ws.extend(bytes(attrs));
        }

        let mut tx = Vec::new();
        if self.era == DIJKSTRA {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        } else if self.era >= ALONZO {
            tx.push(0x84);
            tx.extend(body);
            tx.extend(ws);
            tx.push(0xf5);
        } else {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        }
        tx.push(0xf6);
        tx
    }

    fn decode(&self) -> Result<(), String> {
        decode_transaction(self.era, &self.cbor())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// `Case` with a proposal procedure (body key 20) carrying `action`.
fn with_proposal(era: u16, action: Vec<u8>) -> Case {
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    let mut p = vec![0x81, 0x84];
    p.extend(uint(500_000_000));
    p.extend(bytes(&reward));
    p.extend(action);
    p.extend([0x82, 0x61, b'u']);
    p.extend(bytes(&[0x99; 32]));
    let mut c = Case::new(era);
    c.extra.push((20, p));
    c
}

/// `[0, null, {key: value}, null]`: a parameter change with one field.
fn parameter_change(key: u8, value: Vec<u8>) -> Vec<u8> {
    let mut a = vec![0x84, 0x00, 0xf6, 0xa1];
    a.extend(uint(u64::from(key)));
    a.extend(value);
    a.push(0xf6);
    a
}

/// `[1, null, [major, minor]]`: a hard-fork initiation.
fn hard_fork(major: u64, minor: u64) -> Vec<u8> {
    let mut a = vec![0x83, 0x01, 0xf6, 0x82];
    a.extend(uint(major));
    a.extend(uint(minor));
    a
}

const TOO_BIG_32: u64 = 0x1_0000_0000;

#[test]
fn a_protocol_parameter_update_field_outside_its_type_is_refused() {
    // (key, name, type max)
    let fields: [(u8, &str, u64); 12] = [
        (2, "maxBBSize", u64::from(u32::MAX)),
        (3, "maxTxSize", u64::from(u32::MAX)),
        (4, "maxBHSize", u64::from(u16::MAX)),
        (7, "eMax", u64::from(u32::MAX)),
        (8, "nOpt", u64::from(u16::MAX)),
        (22, "maxValSize", u64::from(u32::MAX)),
        (23, "collateralPercentage", u64::from(u16::MAX)),
        (24, "maxCollateralInputs", u64::from(u16::MAX)),
        (27, "committeeMinSize", u64::from(u16::MAX)),
        (28, "committeeMaxTermLength", u64::from(u32::MAX)),
        (29, "govActionLifetime", u64::from(u32::MAX)),
        (32, "dRepActivity", u64::from(u32::MAX)),
    ];
    for era in [CONWAY, DIJKSTRA] {
        for (key, name, max) in fields {
            with_proposal(era, parameter_change(key, uint(max)))
                .decode()
                .unwrap_or_else(|e| panic!("era {era} {name}: the maximum is accepted: {e}"));
            let err = with_proposal(era, parameter_change(key, uint(max + 1)))
                .decode()
                .expect_err(&format!("era {era} {name}: {} must be refused", max + 1));
            assert!(
                err.contains("does not fit a Word"),
                "era {era} {name}: {err}"
            );
        }
    }
}

#[test]
fn a_dijkstra_only_protocol_parameter_is_bounded_and_non_zero() {
    for (key, name) in [
        (34u8, "maxRefScriptSizePerBlock"),
        (35, "maxRefScriptSizePerTx"),
    ] {
        with_proposal(DIJKSTRA, parameter_change(key, uint(u64::from(u32::MAX))))
            .decode()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        with_proposal(DIJKSTRA, parameter_change(key, uint(TOO_BIG_32)))
            .decode()
            .expect_err(&format!(
                "{name}: above Word32 must be refused, not truncated"
            ));
    }
    with_proposal(DIJKSTRA, parameter_change(36, uint(1)))
        .decode()
        .expect("refScriptCostStride 1");
    for bad in [0u64, TOO_BIG_32] {
        with_proposal(DIJKSTRA, parameter_change(36, uint(bad)))
            .decode()
            .expect_err(&format!("refScriptCostStride {bad}"));
    }
    // refScriptCostMultiplier: tag 30 [numerator, denominator], PositiveInterval.
    let rat = |n: u8, d: u8| vec![0xd8, 0x1e, 0x82, n, d];
    with_proposal(DIJKSTRA, parameter_change(37, rat(1, 2)))
        .decode()
        .expect("positive multiplier");
    with_proposal(DIJKSTRA, parameter_change(37, rat(0, 1)))
        .decode()
        .expect_err("a zero multiplier");
}

#[test]
fn a_governance_action_index_above_word16_is_refused() {
    // [3, [txid, index], ...]: a no-confidence action pointing at a previous action.
    let action = |ix: u64| {
        let mut a = vec![0x82, 0x03, 0x82];
        a.extend(bytes(&[0x12; 32]));
        a.extend(uint(ix));
        a
    };
    for era in [CONWAY, DIJKSTRA] {
        with_proposal(era, action(65535))
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: index 65535: {e}"));
        let err = with_proposal(era, action(65536))
            .decode()
            .expect_err(&format!("era {era}: index 65536"));
        assert!(err.contains("Word16"), "era {era}: {err}");
    }
}

/// `HardForkInitiation`'s `ProtVer`: decoded with `decodeProtVer @era` (`Procedures.hs:948,964`),
/// so the major may not exceed `succ (ProtVerHigh era)`: 12 in a Conway body, 13 in a Dijkstra
/// body (`BaseTypes.hs:254-264`, `Definition/Era.hs:133,141`); the minor is a `Word32`.
#[test]
fn a_hard_fork_initiation_protocol_version_is_range_checked_per_era() {
    // (era, highest accepted major)
    for (era, cap) in [(CONWAY, 12u64), (DIJKSTRA, 13)] {
        for (major, minor) in [(10u64, 0u64), (11, 0), (cap, u64::from(u32::MAX))] {
            with_proposal(era, hard_fork(major, minor))
                .decode()
                .unwrap_or_else(|e| panic!("era {era}: {major}.{minor}: {e}"));
        }
        for (major, minor) in [
            (cap + 1, 0u64),
            (17, 5),
            (0x1_0000_0000, 0),
            (10, TOO_BIG_32),
        ] {
            with_proposal(era, hard_fork(major, minor))
                .decode()
                .expect_err(&format!("era {era}: {major}.{minor} must be refused"));
        }
    }
    // 13.x is the line between the two eras.
    with_proposal(DIJKSTRA, hard_fork(13, 4_000_000_000))
        .decode()
        .expect("Dijkstra accepts 13.x");
    let err = with_proposal(CONWAY, hard_fork(13, 4_000_000_000))
        .decode()
        .expect_err("Conway refuses 13.x");
    assert!(
        err.contains("exceeds the maximum expected version of 12"),
        "{err}"
    );
}

/// `PositiveInterval` (`BaseTypes.hs:504-510`): at least `1 % 10^19`, at most `maxBound % 1`.
#[test]
fn a_ref_script_cost_multiplier_below_one_over_ten_to_the_19_is_refused() {
    let rat = |n: u64, d: u64| {
        let mut v = vec![0xd8, 0x1e, 0x82];
        v.extend(uint(n));
        v.extend(uint(d));
        v
    };
    for (n, d) in [(1u64, 10_000_000_000_000_000_000u64), (1, 2), (u64::MAX, 1)] {
        with_proposal(DIJKSTRA, parameter_change(37, rat(n, d)))
            .decode()
            .unwrap_or_else(|e| panic!("{n}/{d} is inside the bounds: {e}"));
    }
    for (n, d) in [(0u64, 1u64), (1, u64::MAX), (1, 10_000_000_000_000_000_001)] {
        with_proposal(DIJKSTRA, parameter_change(37, rat(n, d)))
            .decode()
            .expect_err(&format!("{n}/{d} is below 1 % 10^19"));
    }
}
