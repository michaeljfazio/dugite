//! A genesis staking pool's `margin` is a `UnitInterval` (`ppMargin`), read exactly as Haskell
//! reads it (`Scientific` -> `Rational` -> `boundRational`, cardano-ledger `95b369053fd3`
//! `BaseTypes.hs` L438-463) and handed to pool registration through `genesis_pool_registration`.
//!
//! It used to be an `f64` converted with `10u64.pow(decimals)` and `(margin * denom).round() as
//! u64`: the power wraps in release and panics in debug from 20 decimals, and the saturating
//! cast turned a negative margin into 0 and a value above `u64::MAX / denom` into a wrong one.

use super::genesis_pool_registration;
use crate::genesis::ShelleyGenesisPool;
use dugite_primitives::hash::Hash28;

const POOL: &str = "00000000000000000000000000000000000000000000000000000001";
const VRF: &str = "62d546a35e1be66a2b06e29558ef33f4222f1c466adbb59b52d800964d4e60ec";

fn pool(margin: &str) -> Result<ShelleyGenesisPool, String> {
    serde_json::from_str(&format!(
        r#"{{ "cost": 340000000, "margin": {margin}, "metadata": null, "owners": [],
            "pledge": 1, "poolId": "{POOL}", "vrf": "{VRF}", "relays": [],
            "rewardAccount": {{ "credential": {{ "keyHash": "00000000000000000000000000000000000000000000000000000099" }},
                                "network": "Testnet" }} }}"#
    ))
    .map_err(|e| e.to_string())
}

fn registered_margin(margin: &str) -> (u64, u64) {
    let p = pool(margin).unwrap_or_else(|e| panic!("margin {margin}: {e}"));
    let reg = genesis_pool_registration(Hash28::from_hex(POOL).unwrap(), &p);
    (reg.margin_numerator, reg.margin_denominator)
}

#[test]
fn a_margin_haskell_accepts_registers_exactly() {
    assert_eq!(registered_margin("0.02"), (1, 50));
    assert_eq!(registered_margin("0"), (0, 1));
    assert_eq!(registered_margin("1"), (1, 1));
    assert_eq!(registered_margin("1e-2"), (1, 100));
    assert_eq!(registered_margin("0.50000000000000000000"), (1, 2));
    // 19 decimals: an f64 cannot hold this and the old conversion wrapped `10^19` arithmetic
    assert_eq!(
        registered_margin("0.1234567890123456789"),
        (1_234_567_890_123_456_789, 10_000_000_000_000_000_000)
    );
}

#[test]
fn a_margin_haskell_refuses_is_refused_when_the_genesis_is_parsed() {
    for (value, why) in [
        ("-0.5", "negative"),
        ("1.5", "outside of bounds"),
        ("6.777777777777778e66", "too big"),
        // 20 decimals: `10u64.pow(20)` panics in debug and wraps in release
        ("0.00000000000000000001", "too precise"),
        ("0.12345678901234567890123", "too precise"),
    ] {
        let err = pool(value)
            .err()
            .unwrap_or_else(|| panic!("margin {value} must be refused"));
        assert!(err.contains(why), "{value}: {err}");
        assert!(err.contains("margin"), "{value} must name the field: {err}");
    }
}

/// `StakePoolParams <$> ((obj .: "poolId") <|> (obj .: "publicKey")) ... <*> ((obj .:
/// "accountAddress") <|> (obj .: "rewardAccount"))` (cardano-ledger 8af7a3a915,
/// `State/StakePool.hs` L595, L601): the first name that parses wins and the other is not
/// read; a first name that does not parse leaves the choice to the second.
#[test]
fn a_pool_with_both_names_of_a_field_is_read_as_haskell_reads_it() {
    const ACCOUNT_99: &str = r#"{ "credential": { "keyHash": "00000000000000000000000000000000000000000000000000000099" }, "network": "Testnet" }"#;
    const ACCOUNT_77: &str = r#"{ "credential": { "keyHash": "00000000000000000000000000000000000000000000000000000077" }, "network": "Testnet" }"#;
    let parse = |ids: &str, accounts: &str| -> Result<ShelleyGenesisPool, String> {
        serde_json::from_str(&format!(
            r#"{{ "cost": 340000000, "margin": 0, "metadata": null, "owners": [], "pledge": 1,
                "vrf": "{VRF}", "relays": [] {ids} {accounts} }}"#
        ))
        .map_err(|e| e.to_string())
    };
    let pool_id = format!(r#", "poolId": "{POOL}""#);
    let account = format!(r#", "accountAddress": {ACCOUNT_99}"#);
    let account_of = |p: &ShelleyGenesisPool| p.account_address.to_bytes()[28];

    // Accepted by Haskell: the other name is malformed and never decides.
    let accepted = [
        (
            "a malformed publicKey beside a poolId",
            format!(r#"{pool_id}, "publicKey": "ab""#),
            account.clone(),
            0x99,
        ),
        (
            "a malformed poolId beside a publicKey",
            format!(r#", "poolId": 7, "publicKey": "{POOL}""#),
            account.clone(),
            0x99,
        ),
        (
            "a null poolId beside a publicKey",
            format!(r#", "poolId": null, "publicKey": "{POOL}""#),
            account.clone(),
            0x99,
        ),
        (
            "the old names alone",
            format!(r#", "publicKey": "{POOL}""#),
            format!(r#", "rewardAccount": {ACCOUNT_77}"#),
            0x77,
        ),
        (
            "both account names: accountAddress wins",
            pool_id.clone(),
            format!(r#", "accountAddress": {ACCOUNT_99}, "rewardAccount": {ACCOUNT_77}"#),
            0x99,
        ),
        (
            "a malformed rewardAccount beside an accountAddress",
            pool_id.clone(),
            format!(r#", "accountAddress": {ACCOUNT_99}, "rewardAccount": 5"#),
            0x99,
        ),
        (
            "a malformed accountAddress beside a rewardAccount",
            pool_id.clone(),
            format!(
                r#", "accountAddress": {{ "network": "Testnet" }}, "rewardAccount": {ACCOUNT_77}"#
            ),
            0x77,
        ),
    ];
    for (name, ids, accounts, want) in accepted {
        let pool = parse(&ids, &accounts).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(account_of(&pool), want, "{name}");
    }

    // Refused by Haskell: neither name parses.
    let refused = [
        (
            "neither id",
            String::new(),
            account.clone(),
            "missing field `poolId`",
        ),
        (
            "both ids malformed",
            r#", "poolId": "ab", "publicKey": "cd""#.to_string(),
            account.clone(),
            "`publicKey`",
        ),
        (
            "a malformed poolId alone",
            r#", "poolId": "ab""#.to_string(),
            account.clone(),
            "`poolId`",
        ),
        (
            "a malformed publicKey alone",
            r#", "publicKey": "ab""#.to_string(),
            account.clone(),
            "`publicKey`",
        ),
        (
            "neither account",
            pool_id.clone(),
            String::new(),
            "missing field `accountAddress`",
        ),
        (
            "both accounts malformed",
            pool_id.clone(),
            r#", "accountAddress": 1, "rewardAccount": 2"#.to_string(),
            "`rewardAccount`",
        ),
    ];
    for (name, ids, accounts, reason) in refused {
        match parse(&ids, &accounts) {
            Ok(_) => panic!("{name}: accepted"),
            Err(e) => assert!(e.contains(reason), "{name}: {e}"),
        }
    }
}

/// `blsKey` is optional, and a pool that has one is registered with it from epoch 0
/// (`mkStakePoolState (nes ^. nesELL) ..`, cardano-ledger 12.0.1 `Shelley/Transition.hs` L541).
#[test]
fn a_pool_key_is_registered_from_the_genesis_epoch() {
    let with_key = |json: &str| -> Result<ShelleyGenesisPool, String> {
        serde_json::from_str(&format!(
            r#"{{ "cost": 340000000, "margin": 0, "metadata": null, "owners": [], "pledge": 1,
                "poolId": "{POOL}", "vrf": "{VRF}", "relays": [], "blsKey": {json},
                "accountAddress": {{ "credential": {{ "keyHash": "{POOL}" }}, "network": "Testnet" }} }}"#
        ))
        .map_err(|e| e.to_string())
    };
    let (key, proof) = dugite_crypto::leios::registration_key(&[1; 32]).unwrap();
    let json = |key: &[u8], proof: &[u8]| {
        format!(
            r#"{{ "blsPubKey": "{}", "blsPossessionProof": "{}" }}"#,
            hex::encode(key),
            hex::encode(proof)
        )
    };
    let registered = |json: &str| {
        let pool = with_key(json).unwrap();
        genesis_pool_registration(Hash28::from_hex(POOL).unwrap(), &pool).bls_key
    };
    assert_eq!(registered("null"), None);
    assert_eq!(
        registered(&json(&key, &proof)),
        Some(dugite_ledger::state::RegisteredBlsKey::Active {
            public_key: key.to_vec(),
            registered_in: dugite_primitives::time::EpochNo(0),
        })
    );
    for refused in [
        json(&key[..96], &proof),
        json(&key, &[1; 96]),
        json(&proof, &key),
        r#"{ "blsPubKey": "00" }"#.into(),
        "7".into(),
    ] {
        assert!(with_key(&refused).is_err(), "{refused}");
    }
}
