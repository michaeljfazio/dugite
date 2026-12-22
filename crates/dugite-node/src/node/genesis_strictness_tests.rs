//! A node starts on every genesis set dugite ships or generates, and refuses a Shelley
//! genesis cardano-node refuses, entry by entry.
//!
//! Everything goes through `Node::new`, so what is asserted is what the node starts with.
//! `tests/fixtures/local-devnet-genesis` is an unedited `testnet/local-devnet/setup.sh`
//! output (cardano-cli 11.7.0.0 `create-testnet-data`, then setup.sh's own rewrites).
//!
//! Haskell: cardano-ledger 95b369053fd3, `Shelley/Genesis.hs` L403-526 (`FromJSON`),
//! `Cardano/Ledger/Address.hs` L250-261, `State/StakePool.hs` L589-604.

use std::path::{Path, PathBuf};

use dugite_primitives::credentials::Pointer;
use dugite_primitives::hash::Hash28;
use dugite_primitives::transaction::Relay;
use serde_json::{json, Value};

use super::era_tag_tests::try_build_node_with_config;
use super::Node;
use crate::config::NodeConfig;
use crate::genesis::ShelleyGenesis;

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn devnet_dir() -> PathBuf {
    manifest_dir().join("tests/fixtures/local-devnet-genesis")
}

/// Every genesis set the repository ships or generates.
fn genesis_dirs() -> [(&'static str, PathBuf); 4] {
    let shipped = |net: &str| manifest_dir().join("../../config").join(net);
    [
        ("mainnet", shipped("mainnet")),
        ("preprod", shipped("preprod")),
        ("preview", shipped("preview")),
        ("local devnet", devnet_dir()),
    ]
}

fn in_memory() -> dugite_storage::StorageConfig {
    let mut s = dugite_storage::StorageConfig::default();
    s.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    s
}

/// `Node::new` on the four genesis files of `dir`.
fn start(dir: &Path) -> anyhow::Result<Node> {
    let shelley: Value = serde_json::from_slice(&std::fs::read(dir.join("shelley-genesis.json"))?)?;
    let file = |era: &str| {
        let path = dir.join(format!("{era}-genesis.json"));
        Some(path.to_str().expect("utf-8 path").to_string())
    };
    let config = NodeConfig {
        byron_genesis_file: file("byron"),
        shelley_genesis_file: file("shelley"),
        alonzo_genesis_file: file("alonzo"),
        conway_genesis_file: file("conway"),
        network_magic: shelley["networkMagic"].as_u64(),
        ..NodeConfig::default()
    };
    let db = tempfile::tempdir()?;
    try_build_node_with_config(db.path(), in_memory(), config)
}

/// The devnet genesis set with `edit` applied to the Shelley file.
fn devnet_with(edit: impl FnOnce(&mut Value)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for era in ["byron", "shelley", "alonzo", "conway"] {
        let name = format!("{era}-genesis.json");
        std::fs::copy(devnet_dir().join(&name), dir.path().join(&name)).expect("copy");
    }
    let path = dir.path().join("shelley-genesis.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    edit(&mut v);
    std::fs::write(&path, v.to_string()).expect("write");
    dir
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_starts_on_every_shipped_and_generated_genesis_set() {
    for (name, dir) in genesis_dirs() {
        start(&dir).unwrap_or_else(|e| panic!("{name}: {e:#}"));
    }

    let node = start(&devnet_dir()).expect("devnet");
    let ledger = node.ledger_state.read().await;
    assert_eq!(
        (
            ledger.utxo.utxo_set.len(),
            ledger.certs.pool_params.len(),
            ledger.certs.delegations.len()
        ),
        (2 + 21, 2, 20),
        "two Byron and 21 Shelley funds, two pools, 20 delegations"
    );
    let pool = Hash28::from_hex("5af5174916a47551db897546a0c737a4c623fb32b04d53e8272c9884")
        .expect("pool id");
    assert_eq!(
        ledger.certs.pool_params[&pool].relays,
        vec![Relay::SingleHostAddr {
            port: Some(3002),
            ipv4: Some([127, 0, 0, 1]),
            ipv6: None,
        }],
        "the pool keeps the relays the genesis gives it"
    );
}

/// The hash may have any length, as in Haskell, and is kept as given.
#[tokio::test(flavor = "multi_thread")]
async fn a_genesis_pool_keeps_its_metadata() {
    for hash in ["cd".repeat(32), "ab00".to_string()] {
        let dir = devnet_with(|v| {
            for pool in v["staking"]["pools"].as_object_mut().unwrap().values_mut() {
                pool["metadata"] = json!({ "url": "https://pool.example", "hash": hash });
            }
        });
        let node = start(dir.path()).expect("devnet with pool metadata");
        let ledger = node.ledger_state.read().await;
        assert_eq!(ledger.certs.pool_params.len(), 2);
        for pool in ledger.certs.pool_params.values() {
            assert_eq!(pool.metadata_url.as_deref(), Some("https://pool.example"));
            assert_eq!(pool.metadata_hash, Some(hex::decode(&hash).unwrap()));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_each_entry_haskell_does_not_parse() {
    type Edit = Box<dyn Fn(&mut Value)>;
    fn edit(f: impl Fn(&mut Value) + 'static) -> Edit {
        Box::new(f)
    }
    fn first(v: &mut Value) -> &mut Value {
        v.as_object_mut().unwrap().values_mut().next().unwrap()
    }
    let payment = "ab".repeat(28);
    let entry = |section: &'static [&'static str], key: String, value: Value| {
        edit(move |v| {
            let map = section.iter().fold(v, |v, k| &mut v[*k]);
            map[&key] = value.clone();
        })
    };
    let fund = |key: String| entry(&["initialFunds"], key, json!(1));
    let without = |key: &'static str| {
        edit(move |v| {
            v.as_object_mut().unwrap().remove(key).expect("present");
        })
    };
    let pool = |key: &'static str, value: Option<Value>| {
        edit(move |v| {
            let pool = first(&mut v["staking"]["pools"]).as_object_mut().unwrap();
            match &value {
                Some(value) => pool.insert(key.into(), value.clone()),
                None => pool.remove(key),
            };
        })
    };

    let entropy = |value: Value| edit(move |v| v["protocolParams"]["extraEntropy"] = value.clone());

    let cases: Vec<(&str, Edit, &str)> = vec![
        ("null entropy", entropy(Value::Null), "invalid type: null"),
        (
            "entropy as a bare hash",
            entropy(json!("ab".repeat(32))),
            "invalid type: string",
        ),
        (
            "entropy without a tag",
            entropy(json!({})),
            "missing field `tag`",
        ),
        (
            "entropy of an unknown tag",
            entropy(json!({ "tag": "neutral" })),
            "unknown tag `neutral`",
        ),
        (
            "a nonce without contents",
            entropy(json!({ "tag": "Nonce" })),
            "missing field `contents`",
        ),
        (
            "a short nonce",
            entropy(json!({ "tag": "Nonce", "contents": "ab" })),
            "Invalid string length",
        ),
        (
            "an all-zero nonce, which the ledger state would read as neutral",
            entropy(json!({ "tag": "Nonce", "contents": "00".repeat(32) })),
            "an all-zero nonce is not supported",
        ),
        ("no genDelegs", without("genDelegs"), "genDelegs"),
        ("no initialFunds", without("initialFunds"), "initialFunds"),
        (
            "a short genDelegs key",
            entry(
                &["genDelegs"],
                "ab".into(),
                json!({ "delegate": payment, "vrf": "ab".repeat(32) }),
            ),
            "invalid key hash",
        ),
        (
            "a genDelegs VRF hash of 28 bytes",
            entry(
                &["genDelegs"],
                payment.clone(),
                json!({ "delegate": payment, "vrf": payment }),
            ),
            "Invalid string length",
        ),
        (
            "a bech32 fund",
            fund("addr_test1vztc80na8320zymhjekl40yjsnxkcvhu58x59mc2fuwvgkc332vxv".into()),
            "expected in hex",
        ),
        (
            "a fund with a byte left over",
            fund(format!("60{payment}00")),
            "invalid address",
        ),
        (
            "a fund at an out-of-range pointer",
            fund(format!("40{payment}{}", "0084808000")),
            "invalid address",
        ),
        (
            "a fund at a reward account",
            fund(format!("e0{payment}")),
            "is a reward account",
        ),
        (
            "staking without stake",
            edit(|v| {
                v["staking"].as_object_mut().unwrap().remove("stake");
            }),
            "missing field `stake`",
        ),
        (
            "staking without pools",
            edit(|v| {
                v["staking"].as_object_mut().unwrap().remove("pools");
            }),
            "missing field `pools`",
        ),
        (
            "a short stake key",
            edit(|v| {
                let pool = first(&mut v["staking"]["stake"]).clone();
                v["staking"]["stake"]["ab"] = pool;
            }),
            "invalid key hash",
        ),
        (
            "a delegation to a short pool id",
            edit(|v| *first(&mut v["staking"]["stake"]) = json!("ab")),
            "Invalid string length",
        ),
        (
            "a pool under a key that is not hex",
            edit(|v| {
                let pool = first(&mut v["staking"]["pools"]).clone();
                v["staking"]["pools"]["pool1xyz"] = pool;
            }),
            "invalid key hash",
        ),
        ("no poolId", pool("poolId", None), "missing field `poolId`"),
        ("no vrf", pool("vrf", None), "missing field `vrf`"),
        ("no owners", pool("owners", None), "missing field `owners`"),
        ("no relays", pool("relays", None), "missing field `relays`"),
        (
            "no metadata",
            pool("metadata", None),
            "missing field `metadata`",
        ),
        (
            "a metadata hash that is not hex",
            pool("metadata", Some(json!({ "url": "", "hash": "xy" }))),
            "invalid hex",
        ),
        (
            "a short owner",
            pool("owners", Some(json!(["ab"]))),
            "Invalid string length",
        ),
        (
            "a relay of no known kind",
            pool("relays", Some(json!([{ "host": {} }]))),
            "unknown variant",
        ),
        (
            "no reward account",
            pool("accountAddress", None),
            "missing field `accountAddress`",
        ),
        (
            "a reward account without a credential",
            pool("accountAddress", Some(json!({ "network": "Testnet" }))),
            "missing field `credential`",
        ),
        (
            "a reward account with a short credential",
            pool(
                "accountAddress",
                Some(json!({ "network": "Testnet", "credential": { "keyHash": "ab" } })),
            ),
            "Invalid string length",
        ),
    ];
    for (name, edit, reason) in cases {
        let dir = devnet_with(|v| edit(v));
        match start(dir.path()) {
            Ok(_) => panic!("{name}: the node started"),
            Err(e) => assert!(format!("{e:#}").contains(reason), "{name}: {e:#}"),
        }
    }
}

/// Every key of the Haskell parser: cardano-ledger 8af7a3a915, `Shelley/Genesis.hs` L494-513
/// (`ShelleyGenesis`) and L403-425 (its `protocolParams`), `Cardano/Ledger/BaseTypes.hs`
/// L232-237 (`ProtVer`). `.:` is required, `.:?` optional, where `null` counts as absent.
#[test]
fn each_shelley_genesis_key_is_required_or_optional_as_in_haskell() {
    let required: [&[&str]; 3] = [
        &[
            "systemStart",
            "networkMagic",
            "networkId",
            "activeSlotsCoeff",
            "securityParam",
            "epochLength",
            "slotsPerKESPeriod",
            "maxKESEvolutions",
            "slotLength",
            "updateQuorum",
            "maxLovelaceSupply",
            "protocolParams",
            "genDelegs",
            "initialFunds",
        ],
        &[
            "minFeeA",
            "minFeeB",
            "maxBlockBodySize",
            "maxTxSize",
            "maxBlockHeaderSize",
            "keyDeposit",
            "poolDeposit",
            "eMax",
            "nOpt",
            "a0",
            "rho",
            "tau",
            "decentralisationParam",
            "extraEntropy",
            "protocolVersion",
        ],
        &["major", "minor"],
    ];
    let optional: [&[&str]; 2] = [
        &["staking", "extraConfig"],
        &["minUTxOValue", "minPoolCost"],
    ];
    let parents: [&[&str]; 3] = [
        &[],
        &["protocolParams"],
        &["protocolParams", "protocolVersion"],
    ];
    // The genesis with `key` under `parent` removed, or set to `null`.
    let load = |parent: &[&str], key: &str, null: bool| {
        let dir = devnet_with(|v| {
            let map = parent.iter().fold(v, |v, k| &mut v[*k]);
            let map = map.as_object_mut().unwrap();
            if null {
                map.insert(key.into(), Value::Null);
            } else {
                map.remove(key);
            }
        });
        ShelleyGenesis::load_with_hash(&dir.path().join("shelley-genesis.json")).map(|(g, _)| g)
    };
    for (parent, keys) in parents.iter().zip(required) {
        for key in keys {
            let e = load(parent, key, false).expect_err(key);
            assert!(
                format!("{e:#}").contains(&format!("missing field `{key}`")),
                "{key}: {e:#}"
            );
            assert!(load(parent, key, true).is_err(), "{key}: null");
        }
    }
    for (parent, keys) in parents.iter().zip(optional) {
        for key in keys {
            for null in [false, true] {
                let g = load(parent, key, null).unwrap_or_else(|e| panic!("{key}: {e:#}"));
                let p = &g.protocol_params;
                match *key {
                    "minUTxOValue" => assert_eq!(p.min_u_tx_o_value, 0),
                    "minPoolCost" => assert_eq!(p.min_pool_cost, 0),
                    "staking" => assert!(g.staking.is_none()),
                    _ => assert!(g.extra_config.is_none()),
                }
            }
        }
    }
}

/// `ppExtraEntropy` starts as the genesis value and is a term of the epoch nonce from Shelley
/// to Alonzo (`tickTransition`, `Cardano/Protocol/TPraos/Rules/Tickn.hs`), not from Babbage on.
#[tokio::test(flavor = "multi_thread")]
async fn the_genesis_extra_entropy_enters_the_epoch_nonce_before_babbage_only() {
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::{blake2b_256, Hash32};
    const ENTROPY: [u8; 32] = [0xe7; 32];
    let hex = Hash32::from_bytes(ENTROPY).to_hex();
    for (value, held) in [
        (json!({ "tag": "NeutralNonce" }), None),
        (
            json!({ "tag": "NeutralNonce", "contents": hex.clone() }),
            None,
        ),
        (
            json!({ "tag": "Nonce", "contents": hex.clone() }),
            Some(ENTROPY),
        ),
    ] {
        let dir = devnet_with(|v| {
            v["protocolParams"]["protocolVersion"]["major"] = json!(6);
            v["protocolParams"]["extraEntropy"] = value.clone();
        });
        let node = start(dir.path()).unwrap_or_else(|e| panic!("{value}: {e:#}"));
        let ledger = node.ledger_state.read().await;
        assert_eq!(
            ledger.consensus.extra_entropy,
            held.map_or(Hash32::ZERO, Hash32::from_bytes),
            "{value}"
        );

        // No block yet: the candidate nonce is the genesis hash, the previous hash neutral.
        let genesis = std::fs::read(dir.path().join("shelley-genesis.json")).expect("read");
        let two_terms = blake2b_256(&genesis);
        let with_entropy = match held {
            Some(e) => blake2b_256(&[two_terms.as_bytes().as_slice(), &e].concat()),
            None => two_terms,
        };
        let slot = ledger.first_slot_of_epoch(1);
        for (era, expected) in [
            (Era::Shelley, with_entropy),
            (Era::Allegra, with_entropy),
            (Era::Mary, with_entropy),
            (Era::Alonzo, with_entropy),
            (Era::Babbage, two_terms),
            (Era::Conway, two_terms),
            (Era::Dijkstra, two_terms),
        ] {
            assert_eq!(
                ledger.epoch_nonce_for_slot_in(slot, era),
                expected,
                "{value} {era:?}"
            );
        }

        // The N2C genesis reply carries it: `[0]`, or `[1, hash]`, as parameter 13.
        let (genesis, _) =
            ShelleyGenesis::load_with_hash(&dir.path().join("shelley-genesis.json")).unwrap();
        let params = super::query::genesis_config_snapshot(&genesis).protocol_params;
        let mut reply = Vec::new();
        super::n2c_query::encoding::encode_shelley_pparams_v21(
            &mut minicbor::Encoder::new(&mut reply),
            &params,
        );
        let mut d = minicbor::Decoder::new(&reply);
        assert_eq!(d.array().unwrap(), Some(17));
        for _ in 0..13 {
            d.skip().unwrap();
        }
        let len = d.array().unwrap().unwrap();
        let reported = match (len, d.u8().unwrap()) {
            (1, 0) => None,
            (2, 1) => Some(d.bytes().unwrap().to_vec()),
            other => panic!("not a nonce: {other:?}"),
        };
        assert_eq!(reported, held.map(|e| e.to_vec()), "{value}");
    }
}

/// The numbers Haskell reads as `Word32`, `Word16` or a protocol `Version`: the largest one
/// loads unchanged and the next one is refused.
#[test]
fn a_shelley_genesis_number_is_refused_above_its_haskell_width() {
    type Held = fn(&ShelleyGenesis) -> u64;
    let (word16, word32) = (u64::from(u16::MAX), u64::from(u32::MAX));
    let limits: [(&[&str], u64, Held); 8] = [
        (&["networkMagic"], word32, |g| g.network_magic),
        (&["protocolParams", "maxBlockBodySize"], word32, |g| {
            g.protocol_params.max_block_body_size
        }),
        (&["protocolParams", "maxTxSize"], word32, |g| {
            g.protocol_params.max_tx_size
        }),
        (&["protocolParams", "maxBlockHeaderSize"], word16, |g| {
            g.protocol_params.max_block_header_size
        }),
        (&["protocolParams", "eMax"], word32, |g| {
            g.protocol_params.e_max
        }),
        (&["protocolParams", "nOpt"], word16, |g| {
            g.protocol_params.n_opt
        }),
        (&["protocolParams", "protocolVersion", "major"], 13, |g| {
            g.protocol_params.protocol_version.major
        }),
        (
            &["protocolParams", "protocolVersion", "minor"],
            word32,
            |g| g.protocol_params.protocol_version.minor,
        ),
    ];
    for (path, max, held) in limits {
        let load = |value: u64| {
            let dir = devnet_with(|v| {
                *path.iter().fold(v, |v, k| &mut v[*k]) = json!(value);
            });
            ShelleyGenesis::load_with_hash(&dir.path().join("shelley-genesis.json"))
                .map(|(g, _)| held(&g))
        };
        assert_eq!(load(max).unwrap_or_else(|e| panic!("{path:?}: {e:#}")), max);
        let e = format!("{:#}", load(max + 1).expect_err(path[path.len() - 1]));
        assert!(e.contains(&(max + 1).to_string()), "{path:?}: {e}");
    }
}

/// The old field names: `publicKey` is the pool id, `rewardAccount` the account address.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_under_the_old_field_names_registers_the_same() {
    let pools = |node: &Node| {
        let ledger = node.ledger_state.try_read().expect("uncontended");
        let mut pools: Vec<_> = ledger.certs.pool_params.values().cloned().collect();
        pools.sort_by_key(|p| p.pool_id);
        format!("{pools:?}")
    };
    let dir = devnet_with(|v| {
        for pool in v["staking"]["pools"].as_object_mut().unwrap().values_mut() {
            let pool = pool.as_object_mut().unwrap();
            for (new, old) in [("poolId", "publicKey"), ("accountAddress", "rewardAccount")] {
                let value = pool.remove(new).expect("present");
                pool.insert(old.into(), value);
            }
        }
    });
    let new = pools(&start(&devnet_dir()).expect("new names"));
    assert_eq!(pools(&start(dir.path()).expect("old names")), new);
}

/// `injectStakeCredentials` (`Shelley/Transition.hs` L267-305) registers the n-th credential
/// at `Ptr 0 0 n`, in ascending key order; the Conway one (`Conway/Transition.hs` L207-235)
/// registers no pointer. A fund at that pointer is the credential's stake from slot 0.
#[tokio::test(flavor = "multi_thread")]
async fn genesis_staked_credentials_are_registered_at_pointers_before_conway_only() {
    const FUND: u64 = 7_000_000;
    // Pointer (0, 0, 1): the second credential.
    let address = format!("40{}000001", "ab".repeat(28));
    let boot = |major: u64, funded: bool| {
        let dir = devnet_with(|v| {
            v["protocolParams"]["protocolVersion"]["major"] = json!(major);
            if funded {
                v["initialFunds"][&address] = json!(FUND);
            }
        });
        start(dir.path()).unwrap_or_else(|e| panic!("PV {major}: {e:#}"))
    };
    let genesis: Value = serde_json::from_slice(
        &std::fs::read(devnet_dir().join("shelley-genesis.json")).expect("read"),
    )
    .expect("json");
    let mut staked: Vec<Hash28> = genesis["staking"]["stake"]
        .as_object()
        .unwrap()
        .keys()
        .map(|k| Hash28::from_hex(k).expect("key hash"))
        .collect();
    staked.sort();

    let babbage = boot(8, true);
    let ledger = babbage.ledger_state.read().await;
    assert_eq!(ledger.certs.pointer_map.len(), staked.len());
    for (n, cred) in staked.iter().enumerate() {
        let pointer = Pointer {
            slot: 0,
            tx_index: 0,
            cert_index: n as u64,
        };
        assert_eq!(
            ledger.certs.pointer_map.get(&pointer),
            Some(&cred.to_hash32_padded()),
            "credential {n}"
        );
    }
    let mark_stake = |ledger: &dugite_ledger::LedgerState| {
        let mark = ledger.epochs.snapshots.mark.as_ref().expect("mark");
        mark.stake_distribution
            .get(&staked[1].to_hash32_padded())
            .map_or(0, |l| l.0)
    };
    let without_fund = boot(8, false);
    let without_fund = without_fund.ledger_state.read().await;
    assert_eq!(mark_stake(&ledger), mark_stake(&without_fund) + FUND);

    let conway = boot(10, true);
    let conway = conway.ledger_state.read().await;
    assert!(
        conway.certs.pointer_map.is_empty(),
        "Conway has no pointers"
    );
    assert_eq!(mark_stake(&conway), mark_stake(&without_fund));
}

#[test]
fn a_genesis_stake_pointer_carries_into_the_tx_index() {
    let ptr = |i| {
        let p = super::genesis_stake_pointer(i);
        (p.slot, p.tx_index, p.cert_index)
    };
    assert_eq!(ptr(0), (0, 0, 0));
    assert_eq!(ptr(65_535), (0, 0, 65_535));
    assert_eq!(ptr(65_536), (0, 1, 0));
    assert_eq!(ptr(65_536 * 2 + 3), (0, 2, 3));
}

/// Embedded data is read in ascending key order (aeson's `KeyMap` is a `Data.Map`); an
/// injection file is streamed, so its own order holds.
#[test]
fn an_injection_file_keeps_its_order_and_embedded_data_is_sorted() {
    let (a, b) = ("aa".repeat(28), "bb".repeat(28));
    let pool = "5af5174916a47551db897546a0c737a4c623fb32b04d53e8272c9884";
    let descending = format!(r#"{{ "{b}": "{pool}", "{a}": "{pool}" }}"#);
    let staked = |source: String| {
        let dir = devnet_with(|v| v["staking"]["stake"] = json!({}));
        std::fs::write(dir.path().join("stake.json"), &descending).expect("write");
        // Spliced as text: `serde_json::Value` would sort the keys itself.
        let path = dir.path().join("shelley-genesis.json");
        let text = std::fs::read_to_string(&path).expect("read").replacen(
            '{',
            &format!(r#"{{ "extraConfig": {{ "stakeCredentials": {source} }}, "#),
            1,
        );
        std::fs::write(&path, text).expect("write");
        let (genesis, _) = ShelleyGenesis::load_with_hash(&path).expect("loads");
        let stake = genesis.staking.expect("staking").stake;
        stake.iter().map(|(k, _)| k.to_hex()).collect::<Vec<_>>()
    };
    let hash = dugite_primitives::hash::blake2b_256(descending.as_bytes()).to_hex();
    assert_eq!(
        staked(format!(r#"{{ "data": {descending} }}"#)),
        [a.clone(), b.clone()]
    );
    assert_eq!(
        staked(format!(r#"{{ "file": ["stake.json"], "hash": "{hash}" }}"#)),
        [b, a]
    );
}

/// The N2C genesis snapshot reports the ratios the ledger holds, the decentralisation
/// parameter included (1 on mainnet and preprod, not 0).
#[test]
fn the_query_snapshot_reports_the_ledger_ratios_of_every_genesis() {
    let mut decentralisation = Vec::new();
    for (name, dir) in genesis_dirs() {
        let (genesis, _) =
            ShelleyGenesis::load_with_hash(&dir.join("shelley-genesis.json")).expect(name);
        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        genesis.apply_to_protocol_params(&mut params);
        let snapshot = super::query::genesis_config_snapshot(&genesis);
        let p = &snapshot.protocol_params;
        for (field, reported, held) in [
            ("a0", (p.a0_num, p.a0_den), &params.a0),
            ("rho", (p.rho_num, p.rho_den), &params.rho),
            ("tau", (p.tau_num, p.tau_den), &params.tau),
            ("d", (p.d_num, p.d_den), &params.d),
            (
                "activeSlotsCoeff",
                (
                    snapshot.active_slots_coeff_num,
                    snapshot.active_slots_coeff_den,
                ),
                &params.active_slots_coeff,
            ),
        ] {
            assert_eq!(
                reported,
                (held.numerator, held.denominator),
                "{name}: {field}"
            );
        }
        decentralisation.push((name, p.d_num, p.d_den));
    }
    assert_eq!(
        decentralisation,
        [
            ("mainnet", 1, 1),
            ("preprod", 1, 1),
            ("preview", 1, 1),
            ("local devnet", 1, 1)
        ]
    );
}
