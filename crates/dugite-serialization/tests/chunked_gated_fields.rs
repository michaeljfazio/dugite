//! Chunked byte strings in the fields that Haskell reads with `decodeBytes` / `decodeByteArray`:
//! keys, signatures, chain codes, bootstrap attributes, addresses, reward accounts, asset names
//! and script bytes.
//!
//! Both are `ifDecoderVersionAtLeast (natVersion @12) <definite-or-indefinite> <definite>`
//! (`Cardano.Ledger.Binary.Decoding.Decoder`, `decodeBytes` and `decodeByteArray`), so a chunked
//! string is a decode error in every era below Dijkstra and is concatenated at Dijkstra. Each
//! case writes ONE field chunked in an otherwise definite transaction and decodes it through
//! `decode_transaction`, the entry point the block path shares.

use dugite_serialization::decode_transaction;

const SHELLEY: u16 = 1;
const ALLEGRA: u16 = 2;
const MARY: u16 = 3;
const ALONZO: u16 = 4;
const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

/// A byte string: one definite string, or, when `chunked`, the content in 3-byte chunks inside an
/// indefinite string.
fn bytes(content: &[u8], chunked: bool) -> Vec<u8> {
    fn head(n: usize) -> Vec<u8> {
        if n < 24 {
            vec![0x40 | n as u8]
        } else {
            vec![0x58, n as u8]
        }
    }
    if !chunked {
        let mut v = head(content.len());
        v.extend_from_slice(content);
        return v;
    }
    let mut v = vec![0x5f];
    for chunk in content.chunks(3) {
        v.extend(head(chunk.len()));
        v.extend_from_slice(chunk);
    }
    v.push(0xff);
    v
}

/// The field a case writes chunked.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    None,
    OutputAddress,
    AssetName,
    MintAssetName,
    RewardAccount,
    VKey,
    Signature,
    BootstrapVKey,
    BootstrapSignature,
    ChainCode,
    Attributes,
    PlutusV1Script,
    PlutusV2Script,
    PlutusV3Script,
    MapOutputAddress,
    ScriptRefPlutusBytes,
    ScriptRefPlutusV2Bytes,
    PoolRewardAccount,
    ProposalReturnAddress,
    TreasuryWithdrawalAccount,
}

/// `[body, witness set, ...]` of `era`, with `chunk` written as a chunked byte string.
fn tx(era: u16, chunk: Field) -> Vec<u8> {
    let c = |f: Field| chunk == f;
    let mut addr = vec![0x61];
    addr.extend([0x11u8; 28]);

    let mut body: Vec<u8> = Vec::new();
    let mut entries = 3u8;
    // 0: inputs [[txid, 0]]
    body.extend([0x00, 0x81, 0x82, 0x58, 32]);
    body.extend([0x01u8; 32]);
    body.push(0x00);
    // 1: outputs [[address, value]]
    body.extend([0x01, if era >= BABBAGE { 0x83 } else { 0x81 }, 0x82]);
    body.extend(bytes(&addr, c(Field::OutputAddress)));
    if era >= MARY {
        // value [coin, {policy: {name: 1}}]
        body.extend([0x82, 0x1a, 0x00, 0x2d, 0xc6, 0xc0, 0xa1, 0x58, 28]);
        body.extend([0x22u8; 28]);
        body.push(0xa1);
        body.extend(bytes(b"token-name", c(Field::AssetName)));
        body.push(0x01);
    } else {
        body.extend([0x1a, 0x00, 0x2d, 0xc6, 0xc0]);
    }
    if era >= BABBAGE {
        // A map-form output: {0: address, 1: coin, 3: #6.24(bytes .cbor [1, plutus script])}.
        let mut inner = vec![0x82, 0x01];
        inner.extend(bytes(&[0x4f; 40], c(Field::ScriptRefPlutusBytes)));
        body.push(0xa3);
        body.extend([0x00]);
        body.extend(bytes(&addr, c(Field::MapOutputAddress)));
        body.extend([0x01, 0x1a, 0x00, 0x2d, 0xc6, 0xc0, 0x03, 0xd8, 0x18]);
        body.extend(bytes(&inner, false));
        // The same with a PlutusV2 script (tag 2).
        let mut inner = vec![0x82, 0x02];
        inner.extend(bytes(&[0x4e; 40], c(Field::ScriptRefPlutusV2Bytes)));
        body.push(0xa3);
        body.extend([0x00]);
        body.extend(bytes(&addr, false));
        body.extend([0x01, 0x1a, 0x00, 0x2d, 0xc6, 0xc0, 0x03, 0xd8, 0x18]);
        body.extend(bytes(&inner, false));
    }
    // 2: fee
    body.extend([0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    if era <= MARY {
        // 3: ttl
        body.extend([0x03, 0x1a, 0x00, 0x10, 0x00, 0x00]);
        entries += 1;
    }
    // 5: withdrawals {reward account: coin}
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    body.extend([0x05, 0xa1]);
    body.extend(bytes(&reward, c(Field::RewardAccount)));
    body.push(0x05);
    // 4: certificates, one pool registration whose reward account may be chunked.
    body.extend([0x04, 0x81, 0x8a, 0x03]);
    body.extend(bytes(&[0x55; 28], false));
    body.extend(bytes(&[0x66; 32], false));
    body.extend([0x00, 0x00, 0xd8, 0x1e, 0x82, 0x01, 0x0a]);
    body.extend(bytes(&reward, c(Field::PoolRewardAccount)));
    body.push(0x81);
    body.extend(bytes(&[0x88; 28], false));
    body.extend([0x80, 0xf6]);
    entries += 1;
    if era >= CONWAY {
        // 20: one proposal `[deposit, return address, treasury withdrawals, anchor]`.
        body.extend([0x14, 0x81, 0x84, 0x1a, 0x1d, 0xcd, 0x65, 0x00]);
        body.extend(bytes(&reward, c(Field::ProposalReturnAddress)));
        body.extend([0x83, 0x02, 0xa1]);
        body.extend(bytes(&reward, c(Field::TreasuryWithdrawalAccount)));
        body.extend([0x05, 0xf6, 0x82, 0x61, b'u']);
        body.extend(bytes(&[0x99; 32], false));
        entries += 1;
    }
    if era >= MARY {
        // 9: mint {policy: {name: 1}}
        body.extend([0x09, 0xa1, 0x58, 28]);
        body.extend([0x33u8; 28]);
        body.push(0xa1);
        body.extend(bytes(b"minted-name", c(Field::MintAssetName)));
        body.push(0x01);
        entries += 1;
    }
    let mut b = vec![0xa0 | (entries + 1)];
    b.extend(body);

    // The witness set.
    let mut ws: Vec<u8> = Vec::new();
    let mut ws_entries = 2u8;
    ws.extend([0x00, 0x81, 0x82]);
    ws.extend(bytes(&[0x41u8; 32], c(Field::VKey)));
    ws.extend(bytes(&[0x42u8; 64], c(Field::Signature)));
    ws.extend([0x02, 0x81, 0x84]);
    ws.extend(bytes(&[0x43u8; 32], c(Field::BootstrapVKey)));
    ws.extend(bytes(&[0x44u8; 64], c(Field::BootstrapSignature)));
    ws.extend(bytes(&[0x45u8; 32], c(Field::ChainCode)));
    ws.extend(bytes(&[0xa0, 0x01, 0x02, 0x03], c(Field::Attributes)));
    if era >= ALONZO {
        // 3: plutus v1 scripts
        ws.extend([0x03, 0x81]);
        ws.extend(bytes(&[0x4e; 40], c(Field::PlutusV1Script)));
        ws_entries += 1;
    }
    if era >= BABBAGE {
        // 6: plutus v2 scripts
        ws.extend([0x06, 0x81]);
        ws.extend(bytes(&[0x4d; 40], c(Field::PlutusV2Script)));
        ws_entries += 1;
    }
    if era >= CONWAY {
        // 7: plutus v3 scripts
        ws.extend([0x07, 0x81]);
        ws.extend(bytes(&[0x4c; 40], c(Field::PlutusV3Script)));
        ws_entries += 1;
    }
    let mut w = vec![0xa0 | ws_entries];
    w.extend(ws);

    let mut t = Vec::new();
    if era >= ALONZO {
        // [body, witness set, is_valid, auxiliary data]; Dijkstra drops `is_valid`.
        t.push(if era == DIJKSTRA { 0x83 } else { 0x84 });
        t.extend(b);
        t.extend(w);
        if era != DIJKSTRA {
            t.push(0xf5);
        }
        t.push(0xf6);
    } else {
        t.push(0x83);
        t.extend(b);
        t.extend(w);
        t.push(0xf6);
    }
    t
}

/// What the decoded transaction says about the chunked field, as one comparable string.
fn decoded(era: u16, chunk: Field) -> Result<String, String> {
    let t = decode_transaction(era, &tx(era, chunk)).map_err(|e| e.to_string())?;
    let all = format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        t.body.outputs,
        t.body.withdrawals,
        t.body.mint,
        t.witness_set,
        t.body.certificates,
        t.body.proposal_procedures
    );
    Ok(without_raw_cbor(&all))
}

/// `raw_cbor: Some([..])` holds the output's ORIGINAL wire bytes, which differ by design
/// between the two spellings of the same value.
fn without_raw_cbor(debug: &str) -> String {
    let mut out = String::new();
    let mut rest = debug;
    while let Some(i) = rest.find("raw_cbor: Some([") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find("])").expect("raw_cbor closes") + 2;
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn fields_for(era: u16) -> Vec<Field> {
    let mut f = vec![
        Field::OutputAddress,
        Field::RewardAccount,
        Field::VKey,
        Field::Signature,
        Field::BootstrapVKey,
        Field::BootstrapSignature,
        Field::ChainCode,
        Field::Attributes,
    ];
    if era >= MARY {
        f.extend([Field::AssetName, Field::MintAssetName]);
    }
    if era >= ALONZO {
        f.push(Field::PlutusV1Script);
    }
    f.push(Field::PoolRewardAccount);
    if era >= BABBAGE {
        f.extend([
            Field::MapOutputAddress,
            Field::ScriptRefPlutusBytes,
            Field::ScriptRefPlutusV2Bytes,
            Field::PlutusV2Script,
        ]);
    }
    if era >= CONWAY {
        f.extend([
            Field::PlutusV3Script,
            Field::ProposalReturnAddress,
            Field::TreasuryWithdrawalAccount,
        ]);
    }
    f
}

#[test]
fn every_era_decodes_the_definite_twin() {
    for era in [SHELLEY, ALLEGRA, MARY, ALONZO, BABBAGE, CONWAY, DIJKSTRA] {
        decoded(era, Field::None).unwrap_or_else(|e| panic!("era {era}: definite twin: {e}"));
    }
}

#[test]
fn every_era_below_dijkstra_refuses_a_chunked_key_signature_address_name_or_script() {
    for era in [SHELLEY, ALLEGRA, MARY, ALONZO, BABBAGE, CONWAY] {
        for field in fields_for(era) {
            let err = decoded(era, field)
                .expect_err(&format!("era {era}: chunked {field:?} must be refused"));
            assert!(
                err.contains("indefinite"),
                "era {era}: chunked {field:?}: unexpected error {err}"
            );
        }
    }
}

#[test]
fn dijkstra_concatenates_each_chunked_field_to_the_definite_value() {
    let plain = decoded(DIJKSTRA, Field::None).unwrap();
    for field in fields_for(DIJKSTRA) {
        let chunked = decoded(DIJKSTRA, field)
            .unwrap_or_else(|e| panic!("chunked {field:?} must decode at Dijkstra: {e}"));
        assert_eq!(chunked, plain, "chunked {field:?} decodes to another value");
    }
}
