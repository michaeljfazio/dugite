//! A native script with more than 23 scripts in a list hashes as in cardano-cli 11.7.0.0, whose
//! `transaction policyid` gave these hashes.

use dugite_primitives::hash::{blake2b_224_tagged, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::NativeScript;
use dugite_serialization::{decode_native_script_cbor, encode_native_script};

fn signatures(count: usize) -> Vec<NativeScript> {
    // The key hash is the first 28 bytes.
    let mut key = [0; 32];
    key[..28].fill(0x11);
    vec![NativeScript::ScriptPubkey(Hash32::from_bytes(key)); count]
}

#[test]
fn long_lists_hash_as_in_cardano_cli() {
    use NativeScript::*;
    let nested = ScriptAny(vec![ScriptAll(signatures(24)), InvalidBefore(SlotNo(5))]);
    for (script, hash) in [
        (
            ScriptAll(signatures(23)),
            "08559a6f025554f31d954d813bdf27c0863362c6a72c1365fffe4b26",
        ),
        (
            ScriptAll(signatures(24)),
            "5662e44d4bd9198450f27261671aca49148598130d960e8b7e2e81c5",
        ),
        (
            ScriptAny(signatures(23)),
            "9025c8c78051952a0a4a20367554bf11fa4127f9b5b035f66ed4b3cf",
        ),
        (
            ScriptAny(signatures(24)),
            "55fdad90d7e6b3016bfb4d1156cf9503d3ef51c037958c02b2960c57",
        ),
        (
            ScriptNOfK(2, signatures(23)),
            "6f1a0a680842b1f6c121848c5e895b335a1464e831498c71d8774205",
        ),
        (
            ScriptNOfK(2, signatures(24)),
            "7ae7948473d2c64b49e5b05bee03ed386897b1c33f6964f6d77fb1fd",
        ),
        (
            nested,
            "198d7b654545055d2962675982b073ef17f77f072e9fdbb0a6638db0",
        ),
    ] {
        let cbor = encode_native_script(&script);
        assert_eq!(blake2b_224_tagged(0, &cbor).to_hex(), hash);
        assert!(decode_native_script_cbor(&cbor).unwrap() == script);
    }
}

// ── Recorded from cardano-cli 11.7.0.0 (cardano-node 11.2.4), offline ───────────────────────────
//
// `cardano-cli hash script --script-file F`, with F either
//   * a text envelope `{"type": "SimpleScript", "description": "", "cborHex": <the bytes>}`:
//     cardano-cli decodes the bytes and hashes them AS GIVEN, in the definite and the indefinite
//     form alike (every row's hash is `blake2b_224(0x00 || bytes)`), or
//   * the JSON form of the same script (`{"type": "all", "scripts": [...]}`): cardano-cli
//     encodes it itself. Its hash is the one of the definite form up to 23 scripts in a list
//     and of the indefinite form from 24, at every level of nesting.
//
// So the reference never re-encodes a script it decoded, and its own encoder is
// `variableListLenEncoding`.

/// `[0, keyhash]` with the key hash `11` x 28.
fn signature_bytes() -> Vec<u8> {
    let mut b = vec![0x82, 0x00, 0x58, 0x1c];
    b.extend([0x11; 28]);
    b
}

/// A list of `first` followed by signatures up to `count` members, definite or indefinite.
fn list_bytes(first: Option<&[u8]>, count: usize, indefinite: bool) -> Vec<u8> {
    let mut b = if indefinite {
        vec![0x9f]
    } else if count < 24 {
        vec![0x80 | count as u8]
    } else {
        vec![0x98, count as u8]
    };
    if let Some(first) = first {
        b.extend_from_slice(first);
    }
    for _ in 0..count - usize::from(first.is_some()) {
        b.extend(signature_bytes());
    }
    if indefinite {
        b.push(0xff);
    }
    b
}

/// The bytes given to cardano-cli for a recorded row.
fn recorded_bytes(shape: &str, count: usize, indefinite: bool) -> Vec<u8> {
    let with_head = |head: &[u8], list: Vec<u8>| -> Vec<u8> {
        let mut b = head.to_vec();
        b.extend(list);
        b
    };
    let all = |count: usize| with_head(&[0x82, 0x01], list_bytes(None, count, indefinite));
    match shape {
        "all" => all(count),
        "any" => with_head(&[0x82, 0x02], list_bytes(None, count, indefinite)),
        "atLeast" => with_head(&[0x83, 0x03, 0x02], list_bytes(None, count, indefinite)),
        // any [all [24 signatures], after 5]
        "any_of_all24" => {
            let mut b = with_head(&[0x82, 0x02, 0x82], all(24));
            b.extend([0x82, 0x04, 0x05]);
            b
        }
        // all [all [24 signatures], 23 signatures]: 24 members, the first a list of 24
        "all24_of_all24" => with_head(&[0x82, 0x01], list_bytes(Some(&all(24)), 24, indefinite)),
        other => panic!("no such shape: {other}"),
    }
}

/// (shape, members, hash of the definite bytes, hash of the indefinite bytes, hash of the
/// JSON form), all three from cardano-cli.
const RECORDED: [(&str, usize, &str, &str, &str); 11] = [
    (
        "all",
        23,
        "08559a6f025554f31d954d813bdf27c0863362c6a72c1365fffe4b26",
        "be0720f7f6ad95148b96af5e0ddf9377b60fb270e751a98d94bb83be",
        "08559a6f025554f31d954d813bdf27c0863362c6a72c1365fffe4b26",
    ),
    (
        "any",
        23,
        "9025c8c78051952a0a4a20367554bf11fa4127f9b5b035f66ed4b3cf",
        "2ab211bf871df9ec2a934d345ffcac69811dcd474c49b3ef153524a5",
        "9025c8c78051952a0a4a20367554bf11fa4127f9b5b035f66ed4b3cf",
    ),
    (
        "atLeast",
        23,
        "6f1a0a680842b1f6c121848c5e895b335a1464e831498c71d8774205",
        "48abf2674251ece3bc788cc9d52cd921973f021b974ea7817bf1c85f",
        "6f1a0a680842b1f6c121848c5e895b335a1464e831498c71d8774205",
    ),
    (
        "all",
        24,
        "3bb1aca9091d14e0e303ae6283d556805d4d3a77b4c61ff8855cce02",
        "5662e44d4bd9198450f27261671aca49148598130d960e8b7e2e81c5",
        "5662e44d4bd9198450f27261671aca49148598130d960e8b7e2e81c5",
    ),
    (
        "any",
        24,
        "28e9da9339d715a75f1e644bc263636b612ce33a6781644316a561ab",
        "55fdad90d7e6b3016bfb4d1156cf9503d3ef51c037958c02b2960c57",
        "55fdad90d7e6b3016bfb4d1156cf9503d3ef51c037958c02b2960c57",
    ),
    (
        "atLeast",
        24,
        "efcb16e05c085d534d7c4590f519bd83e82718270b8e486761e77ddb",
        "7ae7948473d2c64b49e5b05bee03ed386897b1c33f6964f6d77fb1fd",
        "7ae7948473d2c64b49e5b05bee03ed386897b1c33f6964f6d77fb1fd",
    ),
    (
        "all",
        25,
        "85057c6936683f70b8cd19523c231ae7f93f5957548836eefd4e1e77",
        "7bd25b58f4ca35056a6b8eb6f4225c708c2eb58106fd0d533fad506e",
        "7bd25b58f4ca35056a6b8eb6f4225c708c2eb58106fd0d533fad506e",
    ),
    (
        "any",
        25,
        "517c22afea97f0bbd178fb03ddd8a82bf25837847c584f07cefa9f8b",
        "6005ad59b0e18661f1df852b84be276689501b4b5280c6c616ad1c0c",
        "6005ad59b0e18661f1df852b84be276689501b4b5280c6c616ad1c0c",
    ),
    (
        "atLeast",
        25,
        "f84263a53443a6cd020e0e402f356550acb061f60198a41bca1fadff",
        "a7edfdf40b238fc7390b1c5f1091835f8ca166985adc5915335bfa29",
        "a7edfdf40b238fc7390b1c5f1091835f8ca166985adc5915335bfa29",
    ),
    (
        "any_of_all24",
        2,
        "6d28895aebe281a66da57829a375722e7a336e0442e7846cbe0150c1",
        "198d7b654545055d2962675982b073ef17f77f072e9fdbb0a6638db0",
        "198d7b654545055d2962675982b073ef17f77f072e9fdbb0a6638db0",
    ),
    (
        "all24_of_all24",
        24,
        "52dc3ae6c9bc355dbe364f8b20e8832b44a224b3ef9a9be8023a46dd",
        "d79aaa6da58a2c06a4390adfe234f4fd3243ed056180e0f3b545847f",
        "d79aaa6da58a2c06a4390adfe234f4fd3243ed056180e0f3b545847f",
    ),
];

/// Both forms of every recorded script decode, to the same script; the hash of the bytes as
/// given is cardano-cli's; and `encode_native_script` writes the form cardano-cli writes.
#[test]
fn recorded_scripts_decode_in_both_forms_and_encode_as_cardano_cli_does() {
    for (shape, count, definite_hash, indefinite_hash, json_hash) in RECORDED {
        let definite = recorded_bytes(shape, count, false);
        let indefinite = recorded_bytes(shape, count, true);
        let name = format!("{shape} of {count}");

        // What was given to cardano-cli is what is hashed here.
        assert_eq!(
            blake2b_224_tagged(0, &definite).to_hex(),
            definite_hash,
            "{name}: definite"
        );
        assert_eq!(
            blake2b_224_tagged(0, &indefinite).to_hex(),
            indefinite_hash,
            "{name}: indefinite"
        );
        assert_ne!(definite_hash, indefinite_hash, "{name}");

        // cardano-cli took both forms; so does the decoder, and they are one script.
        let script = decode_native_script_cbor(&definite)
            .unwrap_or_else(|e| panic!("{name}: the definite form is refused: {e:?}"));
        let same = decode_native_script_cbor(&indefinite)
            .unwrap_or_else(|e| panic!("{name}: the indefinite form is refused: {e:?}"));
        assert!(script == same, "{name}: the two forms decode differently");

        // A script with no bytes of its own is written as cardano-cli writes the JSON form:
        // definite up to 23 members of a list, indefinite from 24.
        let written = encode_native_script(&script);
        assert_eq!(
            blake2b_224_tagged(0, &written).to_hex(),
            json_hash,
            "{name}: encoded"
        );
        let longest_list = if shape == "any_of_all24" { 24 } else { count };
        let expected = if longest_list <= 23 {
            &definite
        } else {
            &indefinite
        };
        assert_eq!(&written, expected, "{name}: encoded bytes");
    }
}
