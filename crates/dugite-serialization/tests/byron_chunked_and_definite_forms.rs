//! Byron refuses chunked byte strings in key and signature fields, and definite-length
//! delegation and update-vote lists, as cardano-ledger's Byron decoders do.
//!
//! cardano-ledger rev `95b369053fd32422695a81fb7d5289d6dd35eee2` (cardano-node 11.2.3):
//!
//! * Byron decodes at version 1: `Cardano/Ledger/Binary/Decoding/DecCBOR.hs` L134-135,
//!   `fromByronCBOR = toPlainDecoder Nothing byronProtVer decCBOR`, `Version.hs` L162-163
//!   `byronProtVer = natVersion @1`.
//! * `DecCBOR ByteString` is `decodeBytes` (`DecCBOR.hs` L416-418), which is
//!   `ifDecoderVersionAtLeast 12 decodeBytesDefOrIndef decodeBytesDefinite`
//!   (`Decoding/Decoder.hs` L353-363): a chunked string is refused at version 1.
//! * A Byron `Signature` reads that `ByteString` (`eras/byron/crypto/src/Cardano/Crypto/Signing/
//!   Signature.hs` L129-143, `decCBORXSignature = toCborError . CC.xsignature =<< decCBOR`).
//! * A Byron `VerificationKey` reads `decodeBytesCanonical` (`.../Signing/VerificationKey.hs`
//!   L88-97): cborg's canonical bytes decoder takes a DEFINITE string whose length is written
//!   in its shortest form (`Codec/CBOR/Read.hs`, `ConsumeBytesCanonical`, `isIntCanonical`).
//! * `DecCBOR [a]` is `decodeList` (`DecCBOR.hs` L446-448), which below version 2 is
//!   `decodeListWith`, an INDEFINITE list only (`Decoder.hs` L537-543, L553-557). The delegation
//!   payload (`eras/byron/ledger/impl/src/Cardano/Chain/Delegation/Payload.hs` L77-80, a
//!   `[Certificate]`) and the update payload's votes (`Update/Payload.hs` L47-51 and L93-97,
//!   `payloadVotes :: [AVote a]`) are such lists. The proposal slot is a `Maybe`, which at
//!   version 1 is the DEFINITE `decodeMaybeExactLen` (`Decoder.hs` L565-582) and is unchanged.
//!
//! Every real block of the corpus (provenance in `tests/fixtures/byron_blocks/README.md`) is a
//! positive control: the real chain, which cardano-node accepts, uses none of the refused forms.
//! The negative tests rewrite ONE field of a real block's wire bytes, leave every other byte
//! as it was, and decode through the entry point the node uses.

use dugite_serialization::decode_block_with_byron_epoch_length;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/byron_blocks");
const EPOCH_LENGTH: u64 = 21_600;

fn corpus() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_blocks.txt")).unwrap();
    for line in text.lines() {
        let (hash, hexblock) = line.split_once(' ').unwrap();
        out.push((hash.to_string(), hex::decode(hexblock).unwrap()));
    }
    for n in 1..=8 {
        let hexblock = std::fs::read_to_string(format!("{FIXTURES}/pallas_byron{n}.hex")).unwrap();
        out.push((
            format!("pallas_byron{n}"),
            hex::decode(hexblock.trim()).unwrap(),
        ));
    }
    let era = std::fs::read_to_string(format!("{FIXTURES}/preprod_byron_era.hex")).unwrap();
    for (i, line) in era.lines().enumerate() {
        out.push((
            format!("preprod_byron_{i}"),
            hex::decode(line.trim()).unwrap(),
        ));
    }
    out
}

fn decode(wire: &[u8]) -> Result<dugite_primitives::block::Block, String> {
    decode_block_with_byron_epoch_length(wire, EPOCH_LENGTH).map_err(|e| e.to_string())
}

/// Offsets of the children of the array at `at` (definite or indefinite).
fn children(bytes: &[u8], at: usize) -> Vec<usize> {
    let mut d = minicbor::Decoder::new(bytes);
    d.set_position(at);
    let len = d.array().expect("an array");
    let mut out = Vec::new();
    match len {
        Some(n) => {
            for _ in 0..n {
                out.push(d.position());
                d.skip().unwrap();
            }
        }
        None => {
            while bytes[d.position()] != 0xff {
                out.push(d.position());
                d.skip().unwrap();
            }
        }
    }
    out
}

fn end_of(bytes: &[u8], at: usize) -> usize {
    let mut d = minicbor::Decoder::new(bytes);
    d.set_position(at);
    d.skip().unwrap();
    d.position()
}

/// A field of a Byron main block: where its byte string (or list) starts in the wire bytes.
#[derive(Clone, Copy, Debug)]
enum Field {
    /// Consensus data element 1, the block issuer key (`headerGenesisKey`).
    BlockIssuerKey,
    /// The block signature's certificate: issuer key, delegate key, signature.
    CertIssuerKey,
    CertDelegateKey,
    CertSignature,
    /// The block's own signature.
    BlockSignature,
    /// The update proposal's `from` key and signature.
    ProposalKey,
    ProposalSignature,
    /// The first update vote's voter key and signature.
    VoteKey,
    VoteSignature,
}

const KEYS: [Field; 5] = [
    Field::BlockIssuerKey,
    Field::CertIssuerKey,
    Field::CertDelegateKey,
    Field::ProposalKey,
    Field::VoteKey,
];
const SIGNATURES: [Field; 4] = [
    Field::CertSignature,
    Field::BlockSignature,
    Field::ProposalSignature,
    Field::VoteSignature,
];

/// `[1, block]`, `block = [header, body, extra]`: the header, body offsets.
fn header_and_body(wire: &[u8]) -> Option<(usize, usize)> {
    let top = children(wire, 0);
    if wire[top[0]] != 0x01 {
        return None; // an epoch boundary block
    }
    let block = children(wire, top[1]);
    Some((block[0], block[1]))
}

fn locate(wire: &[u8], field: Field) -> Option<usize> {
    let (header, body) = header_and_body(wire)?;
    let consensus = children(wire, header)[3];
    let cons = children(wire, consensus);
    // `[2, [cert, signature]]`
    let sig_wrapper = children(wire, cons[3]);
    let cert_and_sig = children(wire, sig_wrapper[1]);
    let cert = children(wire, cert_and_sig[0]);
    let body_parts = children(wire, body);
    let upd = children(wire, body_parts[3]);
    match field {
        Field::BlockIssuerKey => Some(cons[1]),
        Field::CertIssuerKey => Some(cert[1]),
        Field::CertDelegateKey => Some(cert[2]),
        Field::CertSignature => Some(cert[3]),
        Field::BlockSignature => Some(cert_and_sig[1]),
        Field::ProposalKey | Field::ProposalSignature => {
            let maybe = children(wire, upd[0]);
            let proposal = *maybe.first()?;
            let p = children(wire, proposal);
            Some(if matches!(field, Field::ProposalKey) {
                p[5]
            } else {
                p[6]
            })
        }
        Field::VoteKey | Field::VoteSignature => {
            let vote = *children(wire, upd[1]).first()?;
            let v = children(wire, vote);
            Some(if matches!(field, Field::VoteKey) {
                v[0]
            } else {
                v[3]
            })
        }
    }
}

/// The byte string at `at` as a chunked (indefinite) string of two chunks.
fn chunked(wire: &[u8], at: usize) -> Vec<u8> {
    let end = end_of(wire, at);
    let content_start = end - payload_len(wire, at);
    let content = &wire[content_start..end];
    let (a, b) = content.split_at(content.len() / 2);
    let mut item = vec![0x5f];
    for chunk in [a, b] {
        assert!(chunk.len() < 24 || chunk.len() < 256);
        if chunk.len() < 24 {
            item.push(0x40 | chunk.len() as u8);
        } else {
            item.extend([0x58, chunk.len() as u8]);
        }
        item.extend_from_slice(chunk);
    }
    item.push(0xff);
    splice(wire, at, end, &item)
}

/// The byte string at `at` with its length written one size class wider (`0x58 n` -> `0x59 00 n`).
fn non_canonical_length(wire: &[u8], at: usize) -> Vec<u8> {
    assert_eq!(wire[at], 0x58, "a one-byte length head");
    let end = end_of(wire, at);
    let mut item = vec![0x59, 0x00, wire[at + 1]];
    item.extend_from_slice(&wire[at + 2..end]);
    splice(wire, at, end, &item)
}

fn payload_len(wire: &[u8], at: usize) -> usize {
    match wire[at] {
        h @ 0x40..=0x57 => (h - 0x40) as usize,
        0x58 => wire[at + 1] as usize,
        h => panic!("unexpected byte string head {h:#x}"),
    }
}

fn splice(wire: &[u8], at: usize, end: usize, with: &[u8]) -> Vec<u8> {
    let mut out = wire[..at].to_vec();
    out.extend_from_slice(with);
    out.extend_from_slice(&wire[end..]);
    out
}

/// `9f item* ff` at `at` rewritten as a definite list of the same items.
fn definite_list(wire: &[u8], at: usize) -> Vec<u8> {
    assert_eq!(wire[at], 0x9f, "an indefinite list");
    let items = children(wire, at);
    assert!(items.len() < 24);
    let end = end_of(wire, at);
    let mut list = vec![0x80 | items.len() as u8];
    list.extend_from_slice(&wire[at + 1..end - 1]);
    splice(wire, at, end, &list)
}

#[test]
fn every_real_byron_block_decodes() {
    let blocks = corpus();
    assert!(blocks.len() >= 96, "corpus: {} blocks", blocks.len());
    let (mut votes, mut proposals, mut certs) = (0, 0, 0);
    for (name, wire) in &blocks {
        let block = decode(wire).unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Some(aux) = block.byron.as_ref() {
            votes += aux.upd_votes.len();
            proposals += usize::from(aux.upd_proposal.is_some());
            certs += aux.dlg_certs.len();
        }
    }
    // The vote and proposal fields are exercised by real blocks; the heavyweight-delegation
    // payload of the corpus may be empty (the block signature's own certificate is not part of it).
    assert!(
        votes >= 15 && proposals >= 3,
        "votes {votes}, proposals {proposals}"
    );
    eprintln!(
        "corpus: {} blocks, {votes} votes, {proposals} proposals, {certs} payload certs",
        blocks.len()
    );
}

fn each_located(fields: &[Field], mut check: impl FnMut(&str, &[u8], Field, usize)) -> usize {
    let mut n = 0;
    for (name, wire) in corpus() {
        for &field in fields {
            if let Some(at) = locate(&wire, field) {
                check(&name, &wire, field, at);
                n += 1;
            }
        }
    }
    n
}

#[test]
fn a_chunked_key_is_refused() {
    let n = each_located(&KEYS, |name, wire, field, at| {
        assert_eq!(
            &wire[at..at + 2],
            &[0x58, 0x40],
            "{name} {field:?}: a 64-byte key"
        );
        let err = decode(&chunked(wire, at)).expect_err(&format!("{name} {field:?}: chunked key"));
        assert!(err.contains("bytes"), "{name} {field:?}: {err}");
    });
    assert!(n >= 5 * 50, "{n} tampered keys");
}

#[test]
fn a_chunked_signature_is_refused() {
    let n = each_located(&SIGNATURES, |name, wire, field, at| {
        assert_eq!(
            &wire[at..at + 2],
            &[0x58, 0x40],
            "{name} {field:?}: a 64-byte signature"
        );
        let err =
            decode(&chunked(wire, at)).expect_err(&format!("{name} {field:?}: chunked signature"));
        assert!(err.contains("bytes"), "{name} {field:?}: {err}");
    });
    assert!(n >= 2 * 50, "{n} tampered signatures");
}

/// `decodeBytesCanonical` refuses a length written in a wider form than needed.
#[test]
fn a_non_canonical_key_length_is_refused() {
    let n = each_located(&KEYS, |name, wire, field, at| {
        let err = decode(&non_canonical_length(wire, at))
            .expect_err(&format!("{name} {field:?}: non-canonical key length"));
        assert!(
            err.contains("non-canonical length prefix"),
            "{name} {field:?}: {err}"
        );
    });
    assert!(n >= 5 * 50, "{n} tampered keys");
}

/// A signature is `decodeBytes`, which does not check the length form: the same rewrite decodes.
#[test]
fn a_non_canonical_signature_length_is_accepted() {
    let n = each_located(&SIGNATURES, |name, wire, field, at| {
        decode(&non_canonical_length(wire, at))
            .unwrap_or_else(|e| panic!("{name} {field:?}: decodeBytes accepts it, got {e}"));
    });
    assert!(n >= 2 * 50, "{n} rewritten signatures");
}

#[test]
fn a_definite_delegation_payload_is_refused() {
    let mut n = 0;
    for (name, wire) in corpus() {
        let Some((_, body)) = header_and_body(&wire) else {
            continue;
        };
        let dlg = children(&wire, body)[2];
        // The real payload is an indefinite list (an empty one is `9f ff`).
        assert_eq!(
            wire[dlg], 0x9f,
            "{name}: the real delegation payload is indefinite"
        );
        let bad = if wire[dlg + 1] == 0xff {
            splice(&wire, dlg, dlg + 2, &[0x80])
        } else {
            definite_list(&wire, dlg)
        };
        let err = decode(&bad).expect_err(&format!("{name}: definite delegation payload"));
        assert!(err.contains("decodeListWith"), "{name}: {err}");
        n += 1;
    }
    assert!(n >= 90, "{n} main blocks");
}

/// No block of the corpus carries a delegation certificate in its payload (the payload is `9f ff`
/// throughout), so build one: the block's own signature certificate, copied into the empty
/// payload. The decoder checks structure only (the proof is compared later), so the block
/// still decodes, and the one list reads as Haskell reads it.
#[test]
fn a_non_empty_delegation_payload_is_indefinite_only() {
    let mut n = 0;
    for (name, wire) in corpus() {
        let Some((header, body)) = header_and_body(&wire) else {
            continue;
        };
        let cons = children(&wire, children(&wire, header)[3]);
        let sig_wrapper = children(&wire, cons[3]);
        let cert_and_sig = children(&wire, sig_wrapper[1]);
        let cert = &wire[cert_and_sig[0]..end_of(&wire, cert_and_sig[0])];
        let dlg = children(&wire, body)[2];
        assert_eq!(&wire[dlg..dlg + 2], &[0x9f, 0xff], "{name}: empty payload");

        let mut indefinite = vec![0x9f];
        indefinite.extend_from_slice(cert);
        indefinite.push(0xff);
        let ok = splice(&wire, dlg, dlg + 2, &indefinite);
        let block = decode(&ok).unwrap_or_else(|e| panic!("{name}: indefinite payload: {e}"));
        assert_eq!(block.byron.as_ref().unwrap().dlg_certs.len(), 1, "{name}");

        let mut definite = vec![0x81];
        definite.extend_from_slice(cert);
        let bad = splice(&wire, dlg, dlg + 2, &definite);
        let err = decode(&bad).expect_err(&format!("{name}: definite payload of one"));
        assert!(err.contains("decodeListWith"), "{name}: {err}");
        n += 1;
    }
    assert!(n >= 90, "{n} main blocks");
}

#[test]
fn a_definite_update_vote_list_is_refused() {
    let mut n = 0;
    for (name, wire) in corpus() {
        let Some((_, body)) = header_and_body(&wire) else {
            continue;
        };
        let upd = children(&wire, children(&wire, body)[3]);
        let votes_at = upd[1];
        assert_eq!(
            wire[votes_at], 0x9f,
            "{name}: the real vote list is indefinite"
        );
        let bad = if wire[votes_at + 1] == 0xff {
            splice(&wire, votes_at, votes_at + 2, &[0x80])
        } else {
            definite_list(&wire, votes_at)
        };
        let err = decode(&bad).expect_err(&format!("{name}: definite vote list"));
        assert!(err.contains("decodeListWith"), "{name}: {err}");
        n += 1;
    }
    assert!(n >= 90, "{n} main blocks");
}

/// The proposal slot is a `Maybe`: a definite `[? x]` at version 1 (`decodeMaybeExactLen`),
/// untouched by the list change.
#[test]
fn the_proposal_maybe_stays_definite() {
    for (name, wire) in corpus() {
        let Some((_, body)) = header_and_body(&wire) else {
            continue;
        };
        let upd = children(&wire, children(&wire, body)[3]);
        assert!(
            matches!(wire[upd[0]], 0x80 | 0x81),
            "{name}: a definite Maybe"
        );
    }
}
