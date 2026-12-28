//! Native-script tag 6 (`RequireGuard`) exists only from the Dijkstra era on.
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! - Conway's native script is Allegra's `Timelock`
//!   (`eras/conway/impl/src/Cardano/Ledger/Conway/Scripts.hs:74`,
//!   `type NativeScript ConwayEra = Timelock ConwayEra`), whose decoder ends with
//!   `decRaw n = Invalid n` (`eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:245`),
//!   so every tag above 5 is a decode failure, at every Conway protocol version
//!   (the decoder has no version branch).
//! - Dijkstra's native script is `DijkstraNativeScript`, whose decoder has `6 -> ...
//!   DijkstraRequireGuard cred` (`eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Scripts.hs:291`).
//!
//! A native script reaches a node in three places: the witness set (key 1), an output's
//! reference script (key 3, `#6.24(bytes .cbor [0, script])`) and the auxiliary data's
//! script list. Each is driven here through `decode_transaction` and through a real block
//! (`decode_block`). The script is `any[[6, [0, h]], [5, 2000]]`: the second branch alone
//! satisfies it, so a node that accepts tag 6 admits a spend that Haskell refuses to decode.

#[path = "support/dijkstra.rs"]
mod dijkstra;

use dugite_primitives::transaction::NativeScript;
use dugite_serialization::{
    decode_block, decode_native_script_cbor, decode_transaction, decode_transaction_output,
};

const SHELLEY: u16 = 1;
const ALONZO: u16 = 4;
const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

/// `any[[6, [0, h]], [5, 2000]]`
fn tag6_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x06, 0x82, 0x00, 0x58, 0x1c];
    v.extend_from_slice(&[0x33; 28]);
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0]);
    v
}

/// The same script with the tag-6 branch replaced by `[4, 7]` (legal in every era).
fn plain_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x04, 0x07];
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0]);
    v
}

/// `any[[2, []], [0, h]]`: the plain script restricted to the tags Shelley defines.
fn shelley_plain_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x02, 0x80, 0x82, 0x00, 0x58, 0x1c];
    v.extend_from_slice(&[0x33; 28]);
    v
}

/// Where the script sits in the transaction.
#[derive(Clone, Copy, Debug)]
enum Site {
    Witness,
    ReferenceScript,
    AuxShelleyMa,
    AuxPostAlonzo,
}

const SITES: [Site; 4] = [
    Site::Witness,
    Site::ReferenceScript,
    Site::AuxShelleyMa,
    Site::AuxPostAlonzo,
];

/// An output `{0: addr, 1: 0, 3: #6.24(bytes [0, script])}`.
fn ref_script_output(script: &[u8]) -> Vec<u8> {
    let mut inner = vec![0x82, 0x00];
    inner.extend_from_slice(script);
    let mut o = vec![0xa3, 0x00, 0x58, 0x1d, 0x61];
    o.extend_from_slice(&[0xbb; 28]);
    o.extend_from_slice(&[0x01, 0x00, 0x03, 0xd8, 0x18, 0x58, inner.len() as u8]);
    o.extend_from_slice(&inner);
    o
}

/// `(body, witness set, aux data or None)` for a transaction carrying `script` at `site`.
fn parts(script: &[u8], site: Site) -> (Vec<u8>, Vec<u8>, Option<Vec<u8>>) {
    let mut body = vec![0xa4, 0x00, 0x80, 0x01];
    let mut wits = vec![0xa0];
    let mut aux = None;
    match site {
        Site::Witness => {
            body.push(0x80);
            wits = vec![0xa1, 0x01, 0x81];
            wits.extend_from_slice(script);
        }
        Site::ReferenceScript => {
            body.push(0x81);
            body.extend(ref_script_output(script));
        }
        Site::AuxShelleyMa => {
            body.push(0x80);
            // `[metadata, [scripts]]`
            let mut a = vec![0x82, 0xa0, 0x81];
            a.extend_from_slice(script);
            aux = Some(a);
        }
        Site::AuxPostAlonzo => {
            body.push(0x80);
            // `#6.259 {1: [scripts]}`
            let mut a = vec![0xd9, 0x01, 0x03, 0xa1, 0x01, 0x81];
            a.extend_from_slice(script);
            aux = Some(a);
        }
    }
    body.extend_from_slice(&[0x02, 0x00, 0x03, 0x00]); // fee, then the Shelley-required ttl (#1219)
    (body, wits, aux)
}

/// A standalone transaction for `era_id` (Dijkstra drops the `isValid` flag).
fn tx_bytes(era_id: u16, script: &[u8], site: Site) -> Vec<u8> {
    let (body, wits, aux) = parts(script, site);
    // `isValid` exists from Alonzo to Conway; Shelley..Mary (`ShelleyTx`) and Dijkstra have none.
    let has_is_valid = (4..=6).contains(&era_id);
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend(body);
    v.extend(wits);
    if has_is_valid {
        v.push(0xf5);
    }
    v.extend(aux.unwrap_or_else(|| vec![0xf6]));
    v
}

/// A one-transaction block of `era_tag`: 7 Conway, under the header of the Conway test
/// vector, or 8 Dijkstra.
fn block_bytes(era_tag: u8, script: &[u8], site: Site) -> Vec<u8> {
    if era_tag == 8 {
        let (body, wits, aux) = parts(script, site);
        return dijkstra::block(&[dijkstra::tx(&body, &wits, aux.as_deref())]);
    }
    let path = format!(
        "{}/tests/test_vectors/conway.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let (body, wits, aux) = parts(script, site);
    let mut blk = vec![0x82, era_tag, 0x85];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend(body);
    blk.push(0x81);
    blk.extend(wits);
    match aux {
        Some(a) => {
            blk.extend_from_slice(&[0xa1, 0x00]);
            blk.extend(a);
        }
        None => blk.push(0xa0),
    }
    blk.push(0x80);
    blk
}

fn describe(r: Result<impl std::fmt::Debug, dugite_serialization::SerializationError>) -> String {
    match r {
        Ok(_) => "accepted".to_string(),
        Err(e) => e.to_string(),
    }
}

/// Conway (every protocol version it runs at) refuses tag 6 at every site, with the
/// error `TimelockRaw`'s `decRaw n = Invalid n` gives (`<type> not a valid key: 6`).
#[test]
fn conway_rejects_tag6_at_every_site() {
    for site in SITES {
        let err = decode_transaction(CONWAY, &tx_bytes(CONWAY, &tag6_script(), site))
            .map(|_| ())
            .expect_err(&format!("Conway {site:?}: tag 6 must not decode"));
        let msg = err.to_string();
        assert!(
            msg.contains("not a valid key: 6"),
            "Conway {site:?}: error should be the `Invalid 6` shape, got: {msg}"
        );
    }
}

/// Every era before Dijkstra refuses tag 6 at every site it can occur in.
#[test]
fn every_pre_dijkstra_era_rejects_tag6() {
    for era in [SHELLEY, 2, 3, ALONZO, BABBAGE, CONWAY] {
        for site in SITES {
            // A reference script needs Babbage's output map form.
            if matches!(site, Site::ReferenceScript) && era < BABBAGE {
                continue;
            }
            // Shelley has no post-Alonzo auxiliary-data form.
            if matches!(site, Site::AuxPostAlonzo) && era < ALONZO {
                continue;
            }
            // Shelley's auxiliary data is a bare metadata map (#1169).
            if matches!(site, Site::AuxShelleyMa) && era == SHELLEY {
                continue;
            }
            let r = decode_transaction(era, &tx_bytes(era, &tag6_script(), site));
            assert!(r.is_err(), "era {era} {site:?}: {}", describe(r));
        }
    }
}

/// The same transactions with a legal script decode in every era, so the rejections above
/// are about tag 6 and nothing else in the fixture.
#[test]
fn the_fixture_decodes_without_tag6() {
    for era in [SHELLEY, 2, 3, ALONZO, BABBAGE, CONWAY, DIJKSTRA] {
        for site in SITES {
            if matches!(site, Site::ReferenceScript) && era < BABBAGE {
                continue;
            }
            if matches!(site, Site::AuxPostAlonzo) && era < ALONZO {
                continue;
            }
            if matches!(site, Site::AuxShelleyMa) && era == SHELLEY {
                continue;
            }
            // Shelley's `MultiSig` has no tags 4 and 5, so its control uses tag 2.
            let script = if era == SHELLEY {
                shelley_plain_script()
            } else {
                plain_script()
            };
            let r = decode_transaction(era, &tx_bytes(era, &script, site));
            assert!(r.is_ok(), "era {era} {site:?}: {}", describe(r));
        }
    }
}

/// Dijkstra accepts tag 6 at every site, and keeps it as `RequireGuard`.
#[test]
fn dijkstra_accepts_tag6_at_every_site() {
    for site in SITES {
        let tx = decode_transaction(DIJKSTRA, &tx_bytes(DIJKSTRA, &tag6_script(), site))
            .unwrap_or_else(|e| panic!("Dijkstra {site:?}: {e}"));
        let scripts: Vec<NativeScript> = match site {
            Site::Witness => tx.witness_set.native_scripts.clone(),
            Site::ReferenceScript => tx
                .body
                .outputs
                .iter()
                .filter_map(|o| match &o.script_ref {
                    Some(dugite_primitives::transaction::ScriptRef::NativeScript {
                        script: s,
                        ..
                    }) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            Site::AuxShelleyMa | Site::AuxPostAlonzo => tx
                .auxiliary_data
                .as_ref()
                .map(|a| a.native_scripts.clone())
                .unwrap_or_default(),
        };
        assert_eq!(scripts.len(), 1, "Dijkstra {site:?}: one native script");
        match &scripts[0] {
            NativeScript::ScriptAny(children) => assert!(
                matches!(children[0], NativeScript::RequireGuard(_)),
                "Dijkstra {site:?}: first branch is RequireGuard"
            ),
            other => panic!("Dijkstra {site:?}: unexpected script {other:?}"),
        }
    }
}

/// A block carrying such a transaction is refused for Conway and decodes for Dijkstra.
#[test]
fn a_conway_block_with_a_tag6_script_does_not_decode() {
    for site in SITES {
        let blk = block_bytes(7, &tag6_script(), site);
        let r = decode_block(&blk);
        let msg = describe(r);
        assert!(
            msg.contains("not a valid key: 6"),
            "Conway block {site:?}: expected the `Invalid 6` decode error, got: {msg}"
        );
    }
    // Control: the same block with a legal script decodes, so the failure is the script.
    for site in SITES {
        let r = decode_block(&block_bytes(7, &plain_script(), site));
        assert!(r.is_ok(), "Conway block {site:?}: {}", describe(r));
    }
}

#[test]
fn a_dijkstra_block_with_a_tag6_script_decodes() {
    for site in SITES {
        let r = decode_block(&block_bytes(8, &tag6_script(), site));
        assert!(r.is_ok(), "Dijkstra block {site:?}: {}", describe(r));
    }
}

/// The standalone entry points: a bare script (decoded as Conway, which is what an
/// imported Conway ledger state holds) and an output decoded under its era.
#[test]
fn standalone_script_and_output_decoders_follow_the_era() {
    let s = tag6_script();
    assert!(decode_native_script_cbor(&s).is_err(), "Conway default");
    let out = ref_script_output(&s);
    // era ids of `decode_transaction_output`: 5 Babbage, 6 Conway, 7 Dijkstra.
    assert!(decode_transaction_output(5, &out).is_err());
    assert!(decode_transaction_output(6, &out).is_err());
    assert!(decode_transaction_output(7, &out).is_ok());
}

/// A transaction whose collateral return (body key 16) is an output carrying `script` as
/// its reference script.
fn tx_with_collateral_return(era_id: u16, script: &[u8]) -> Vec<u8> {
    // body `{0: [], 1: [], 2: 0, 16: output}`
    let mut body = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x10];
    body.extend(ref_script_output(script));
    // `isValid` exists from Alonzo to Conway; Shelley..Mary (`ShelleyTx`) and Dijkstra have none.
    let has_is_valid = (4..=6).contains(&era_id);
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend(body);
    v.push(0xa0);
    if has_is_valid {
        v.push(0xf5);
    }
    v.push(0xf6);
    v
}

/// The collateral return (body key 16) is decoded under the transaction's own era: a Conway
/// tx refuses a tag-6 reference script there, a Dijkstra tx accepts it.
#[test]
fn collateral_return_reference_script_follows_the_era() {
    let s = tag6_script();
    let err = decode_transaction(CONWAY, &tx_with_collateral_return(CONWAY, &s))
        .map(|_| ())
        .expect_err("Conway collateral return with a tag-6 reference script");
    assert!(err.to_string().contains("not a valid key: 6"), "{err}");
    assert!(decode_transaction(BABBAGE, &tx_with_collateral_return(BABBAGE, &s)).is_err());
    let tx = decode_transaction(DIJKSTRA, &tx_with_collateral_return(DIJKSTRA, &s))
        .expect("Dijkstra collateral return accepts tag 6");
    assert!(tx.body.collateral_return.is_some());
    // Control: a legal script decodes in Conway, so the rejection is the script.
    assert!(
        decode_transaction(CONWAY, &tx_with_collateral_return(CONWAY, &plain_script())).is_ok()
    );
}

/// A Dijkstra tx whose sub-transaction carries `script` at `site`.
fn tx_with_sub_transaction(script: &[u8], site: Site) -> Vec<u8> {
    let (mut sub_body, wits, aux) = parts(script, site);
    // The shared body has a fee (key 2) and a ttl (key 3); a sub-transaction body has
    // neither. Drop `02 00 03 00`.
    sub_body.truncate(sub_body.len() - 4);
    sub_body[0] = 0xa2;
    let mut sub = vec![0x83];
    sub.extend(sub_body);
    sub.extend(wits);
    sub.extend(aux.unwrap_or_else(|| vec![0xf6]));
    // top-level body `{0: [], 1: [], 2: 0, 23: [sub]}`
    let mut body = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x17, 0x81];
    body.extend(sub);
    let mut t = vec![0x83];
    t.extend(body);
    t.extend([0xa0, 0xf6]);
    t
}

/// Dijkstra sub-transactions decode a tag-6 script in their outputs, witness set and aux
/// data (`DijkstraNativeScript` is the era's script type there too).
#[test]
fn dijkstra_sub_transaction_accepts_tag6_at_every_site() {
    for site in SITES {
        let tx = decode_transaction(DIJKSTRA, &tx_with_sub_transaction(&tag6_script(), site))
            .unwrap_or_else(|e| panic!("Dijkstra sub-tx {site:?}: {e}"));
        let sub = &tx.body.sub_transactions[0];
        let found = match site {
            Site::Witness => sub.witness_set.native_scripts.len(),
            Site::ReferenceScript => sub
                .outputs
                .iter()
                .filter(|o| {
                    matches!(
                        o.script_ref,
                        Some(dugite_primitives::transaction::ScriptRef::NativeScript { .. })
                    )
                })
                .count(),
            Site::AuxShelleyMa | Site::AuxPostAlonzo => sub
                .auxiliary_data
                .as_ref()
                .map_or(0, |a| a.native_scripts.len()),
        };
        assert_eq!(found, 1, "Dijkstra sub-tx {site:?}: the script decoded");
        // Control: the same shape with a legal script decodes too.
        assert!(
            decode_transaction(DIJKSTRA, &tx_with_sub_transaction(&plain_script(), site)).is_ok(),
            "{site:?}"
        );
    }
}
