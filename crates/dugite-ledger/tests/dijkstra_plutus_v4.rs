//! The place of PlutusV4 scripts in the checks of phase 1, as cardano-ledger 12.0.1 has it. dugite
//! does not evaluate them: a transaction that runs one is refused as one it cannot judge.
//!
//! Conway has little to compare: its decoder refuses the language.

#[path = "common/dijkstra_world.rs"]
mod world;

use dugite_ledger::eras::dijkstra_unjudged::runs_unjudged_script;
use dugite_ledger::state::{BlockValidationMode, LedgerError};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, blake2b_256, Hash28};
use dugite_primitives::transaction::*;
use world::*;

/// A PlutusV4 script that succeeds. The languages share their encoding.
fn v4() -> Vec<u8> {
    v3(true)
}

fn v4_hash() -> Hash28 {
    blake2b_224_tagged(4, &v4())
}

/// `deserialiseScript` refuses each (`PlutusLedgerApi/Common/SerialisedScript.hs` L251-263 of
/// plutus 12.0.1): one that does not decode, and, from PlutusV3 on, one with bytes behind it.
fn malformed() -> [Vec<u8>; 2] {
    [vec![1], [v4(), vec![0]].concat()]
}

fn accepted(case: &str, edit: impl Fn(&mut World)) {
    judge_new(case, OK, &edit);
}

fn data(scripts: Vec<Vec<u8>>) -> AuxiliaryData {
    AuxiliaryData {
        metadata: Default::default(),
        native_scripts: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: scripts,
        raw_cbor: None,
    }
}

type Place = fn(&mut World, Vec<u8>);

/// Where a script can stand that does not run, and the refusal of one that is malformed.
const PLACES: [(&str, &str, Place); 6] = [
    ("output", "MalformedReferenceScripts", |w, script| {
        w.create_with(ScriptRef::PlutusV4(script))
    }),
    (
        "collateral return",
        "MalformedReferenceScripts",
        |w, script| {
            w.legacy();
            w.return_collateral_with(ScriptRef::PlutusV4(script));
        },
    ),
    (
        "output of a sub",
        "MalformedReferenceScripts",
        |w, script| {
            w.sub(&[], |sub| {
                let created = output(key_cred(PAYER), 5 * ADA);
                sub.outputs
                    .push(with_script(created, ScriptRef::PlutusV4(script)));
            })
        },
    ),
    ("auxiliary data", "InvalidMetadata", |w, script| {
        let data = data(vec![script]);
        let bytes = dugite_serialization::encode_auxiliary_data(&data);
        w.body().auxiliary_data_hash = Some(blake2b_256(&bytes));
        w.tx.auxiliary_data = Some(data);
    }),
    (
        "second in auxiliary data",
        "InvalidMetadata",
        |w, script| {
            let data = data(vec![v4(), script]);
            let bytes = dugite_serialization::encode_auxiliary_data(&data);
            w.body().auxiliary_data_hash = Some(blake2b_256(&bytes));
            w.tx.auxiliary_data = Some(data);
        },
    ),
    ("auxiliary data of a sub", "InvalidMetadata", |w, script| {
        w.sub(&[], |sub| {
            let data = data(vec![script]);
            let bytes = dugite_serialization::encode_auxiliary_data(&data);
            sub.auxiliary_data_hash = Some(blake2b_256(&bytes));
            sub.auxiliary_data = Some(data);
        })
    }),
];

/// `Rules/Utxow.hs` L314 and L318, `Rules/SubUtxow.hs` L260 and L268: `isValidScript` of every
/// script in the auxiliary data and on the created outputs, whatever `isValid` says.
#[test]
fn a_script_that_does_not_run_is_well_formed() {
    for (place, refusal, put) in PLACES {
        accepted(place, |w| put(w, v4()));
        for script in malformed() {
            judge_new(place, refusal, |w| put(w, script.clone()));
            if place != "collateral return" {
                judge_new(place, refusal, |w| {
                    put(w, script.clone());
                    w.phase_2_invalid();
                });
            }
        }
    }
}

/// A script that decodes to about 20,000 constant nodes, more than one thread may build without
/// the permit for it (`dugite_uplc::big_decode`).
fn large() -> Vec<u8> {
    use dugite_uplc::term::{Constant, Term, TypeTag};
    let elements = vec![Constant::Bool(true); 20_000].into();
    let elem_type = TypeTag::Bool;
    dugite_uplc::Program {
        version: dugite_uplc::Program::version_triple(1, 1, 0),
        term: Term::Const(Constant::ProtoList {
            elem_type,
            elements,
        }),
    }
    .to_cbor()
    .unwrap()
}

/// Wherever a large script is, at every level, a judgement that must not wait for the permit
/// notices that it needs it, and one of a pooled transaction needs none.
#[test]
fn a_large_script_at_any_level_is_not_waited_for() {
    use dugite_ledger::validation::reapply_tx_for_mempool;
    use dugite_uplc::big_decode::{try_reserve, wait_until_free, without_waiting, Busy};
    let witnesses: [(&str, &str, Place); 2] = [
        ("witness", "", |w, script| {
            w.tx.witness_set.plutus_v4_scripts = vec![script];
        }),
        ("witness of a sub", "", |w, script| {
            w.sub(&[], |sub| sub.witness_set.plutus_v4_scripts = vec![script]);
        }),
    ];
    let (taken, is_taken) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let other = std::thread::spawn(move || {
        let _permit = loop {
            if let Some(permit) = try_reserve() {
                break permit;
            }
            wait_until_free();
        };
        taken.send(()).unwrap();
        let _ = released.recv();
    });
    is_taken.recv().unwrap();
    for (place, _, put) in PLACES.into_iter().chain(witnesses) {
        let judged = |script: Vec<u8>| {
            let mut w = World::new(Era::Dijkstra);
            put(&mut w, script);
            w.finish();
            let new = without_waiting(|| w.mempool().is_ok());
            let pooled = without_waiting(|| {
                reapply_tx_for_mempool(
                    &w.tx,
                    &w.ledger.utxo.utxo_set,
                    &w.ledger.epochs.protocol_params,
                    1,
                    600,
                    Some(&w.ledger.slot_config),
                    w.ledger.mempool_validation_context(),
                )
                .is_ok()
            });
            (new, pooled)
        };
        let ordinary = judged(v4());
        assert_eq!(ordinary.0, ordinary.1, "{place}");
        assert_eq!(judged(large()), (Err(Busy), ordinary.1), "{place}");
    }
    drop(release);
    other.join().unwrap();
}

/// Conway has no PlutusV4 in any version (`ledgerLanguageIntroducedIn`).
#[test]
fn conway_refuses_the_language() {
    for major in [10, 11] {
        let mut w = World::new(Era::Conway);
        w.params().protocol_version_major = major;
        w.create_with(ScriptRef::PlutusV4(v4()));
        w.finish();
        let refusal = w.mempool().unwrap_err();
        assert!(refusal.contains("MalformedReferenceScripts"), "{refusal}");
    }
}

/// A script on an output that is read or spent was judged when that was created.
#[test]
fn a_script_that_is_read_and_not_needed_changes_nothing() {
    accepted("read", |w| w.read(ScriptRef::PlutusV4(vec![1])));
    accepted("read beside a script that runs", |w| {
        w.read(ScriptRef::PlutusV4(v4()));
        w.legacy();
    });
}

/// `ExtraneousScriptWitnessesUTXOW` (`Rules/Utxow.hs` L253-290) counts the witnesses of every
/// level, and `MalformedScriptWitnesses` judges them.
#[test]
fn a_witness_is_needed_and_well_formed() {
    let extraneous = "Extraneous script witness";
    judge_new("nobody needs it", extraneous, |w| {
        w.tx.witness_set.plutus_v4_scripts = vec![v4()];
    });
    judge_new("nobody needs that of a sub", extraneous, |w| {
        w.sub(&[], |sub| sub.witness_set.plutus_v4_scripts = vec![v4()]);
    });
    for script in malformed() {
        judge_new("malformed", "MalformedScriptWitnesses", |w| {
            w.tx.witness_set.plutus_v4_scripts = vec![script.clone()];
        });
        judge_new("malformed in a sub", "MalformedScriptWitnesses", |w| {
            w.sub(&[], |sub| {
                sub.witness_set.plutus_v4_scripts = vec![script.clone()];
            });
        });
    }
}

/// An input that the script locks, for a sub-transaction to spend.
fn locked_input(w: &mut World) -> TransactionInput {
    let mut locked = output(Credential::Script(v4_hash()), 50 * ADA);
    locked.datum = OutputDatum::InlineDatum {
        data: PlutusData::Integer(0.into()),
        raw_cbor: None,
    };
    w.ledger.utxo.utxo_set.insert(txin(LOCKED), locked);
    txin(LOCKED)
}

fn spend() -> Redeemer {
    Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data: PlutusData::Integer(0.into()),
        ex_units: ExUnits {
            mem: 1_000_000,
            steps: 500_000_000,
        },
    }
}

/// Every way to provide the script for a level that needs it.
#[test]
fn a_transaction_that_runs_one_is_not_judged() {
    type Edit = fn(&mut World);
    let cases: [(&str, Edit); 5] = [
        ("a witness", |w| {
            w.tx.witness_set.plutus_v4_scripts = vec![v4()];
            w.mint(v4_hash());
            w.redeem(RedeemerTag::Mint);
        }),
        ("on an output it reads", |w| {
            w.read(ScriptRef::PlutusV4(v4()));
            w.mint(v4_hash());
            w.redeem(RedeemerTag::Mint);
        }),
        ("on an output it creates", |w| {
            w.create_with(ScriptRef::PlutusV4(v4()));
            w.mint(v4_hash());
            w.redeem(RedeemerTag::Mint);
        }),
        ("a witness of a sub", |w| {
            let input = locked_input(w);
            w.sub(&[], |sub| {
                sub.inputs.push(input);
                sub.witness_set.plutus_v4_scripts = vec![v4()];
                sub.witness_set.redeemers = vec![spend()];
            });
        }),
        ("a witness of the top level for a sub", |w| {
            let input = locked_input(w);
            w.sub(&[], |sub| {
                sub.inputs.push(input);
                sub.witness_set.redeemers = vec![spend()];
            });
            w.tx.witness_set.plutus_v4_scripts = vec![v4()];
        }),
    ];
    for (case, edit) in cases {
        for is_valid in [true, false] {
            let mut w = World::new(Era::Dijkstra);
            edit(&mut w);
            w.tx.is_valid = is_valid;
            w.finish();
            let utxo = &w.ledger.utxo.utxo_set;
            let form = runs_unjudged_script(&w.tx, utxo);
            assert_eq!(form, Some("a PlutusV4 script"), "{case}");
            match w.clone_of_ledger_applies(BlockValidationMode::ValidateAll) {
                Err(LedgerError::UnjudgedTransaction { form, .. }) => {
                    assert_eq!(form, "a PlutusV4 script", "{case}")
                }
                other => panic!("{case}: {other:?}"),
            }
            // What cardano-node has judged is applied.
            w.clone_of_ledger_applies(BlockValidationMode::ApplyOnly)
                .unwrap();
        }
    }
}

#[test]
fn a_script_without_a_redeemer_is_refused() {
    judge_new("a witness", "Missing Mint redeemer", |w| {
        w.tx.witness_set.plutus_v4_scripts = vec![v4()];
        w.mint(v4_hash());
    });
}

/// `getLanguageView` (`Alonzo/PParams.hs` L554-573): the key of PlutusV4 is 3, its value the cost
/// model as it is, and null without one.
#[test]
fn the_integrity_hash_covers_its_cost_model() {
    let provide: [fn(&mut World); 2] = [
        |w| w.tx.witness_set.plutus_v4_scripts = vec![v4()],
        |w| w.read(ScriptRef::PlutusV4(v4())),
    ];
    let languages: [(&[u8], bool); 4] =
        [(&[4], true), (&[3], false), (&[3, 4], false), (&[], false)];
    for model in [None, Some(vec![100; 251])] {
        for (provide, (languages, agrees)) in provide.iter().flat_map(|p| languages.map(|l| (p, l)))
        {
            let mut w = World::new(Era::Dijkstra);
            w.params().cost_models.plutus_v4 = model.clone();
            provide(&mut w);
            w.mint(v4_hash());
            w.redeem(RedeemerTag::Mint);
            w.v3_runs = false;
            let hash = dugite_serialization::compute_script_integrity_hash(
                &w.tx.witness_set.redeemers,
                &[],
                &w.ledger.epochs.protocol_params.cost_models,
                languages,
                None,
                None,
                true,
            );
            w.body().script_data_hash = Some(hash);
            w.finish();
            // As a test builds it, and with its bytes, as it is received.
            for raw_cbor in [None, Some(dugite_serialization::encode_transaction(&w.tx))] {
                w.tx.raw_cbor = raw_cbor;
                let errors = w.mempool().err().unwrap_or_default();
                let mismatch = errors.contains("Script data hash mismatch");
                assert_eq!(!mismatch, agrees, "{languages:?}: {errors}");
            }
        }
    }
}
