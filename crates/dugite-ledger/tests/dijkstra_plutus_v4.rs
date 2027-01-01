//! PlutusV4 scripts in the checks of phase 1, and what a transaction is worth whose scripts run at
//! the top level, in its sub-transactions, or in both, as cardano-ledger 12.0.1 has it. The context
//! that a script is given is the matter of `dugite-uplc`.
//!
//! Conway has little to compare: its decoder refuses the language.

#[path = "common/dijkstra_world.rs"]
mod world;

use dugite_ledger::state::BlockValidationMode;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, blake2b_256, Hash28};
use dugite_primitives::time::SlotNo;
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
            // An output with the large script needs more than the 20 ADA it has otherwise.
            w.ledger.epochs.protocol_params.ada_per_utxo_byte.0 = 1;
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

/// A PlutusV4 script that does as it is told, whatever it is given.
fn script(succeeds: bool) -> Vec<u8> {
    v3(succeeds)
}

fn hash(succeeds: bool) -> Hash28 {
    blake2b_224_tagged(4, &script(succeeds))
}

/// An input that the script locks, for a sub-transaction to spend.
fn locked_input(w: &mut World, succeeds: bool) -> TransactionInput {
    let mut locked = output(Credential::Script(hash(succeeds)), 50 * ADA);
    locked.datum = OutputDatum::InlineDatum {
        data: PlutusData::Integer(0.into()),
        raw_cbor: None,
    };
    let input = txin(LOCKED + u8::from(succeeds) * 0x10);
    w.ledger.utxo.utxo_set.insert(input.clone(), locked);
    input
}

fn redeemer(tag: RedeemerTag, index: u32) -> Redeemer {
    Redeemer {
        tag,
        index,
        data: PlutusData::Integer(0.into()),
        ex_units: ExUnits {
            mem: 1_000_000,
            steps: 500_000_000,
        },
    }
}

fn v4_world() -> World {
    let mut w = World::new(Era::Dijkstra);
    w.params().cost_models.plutus_v4 = Some(vec![100; 251]);
    w.languages = vec![4];
    w
}

fn mint(w: &mut World, succeeds: bool) {
    w.mint(hash(succeeds));
    w.redeem(RedeemerTag::Mint);
}

/// A sub-transaction that spends what the script locks.
fn sub_that_runs(w: &mut World, succeeds: bool, edit: impl FnOnce(&mut SubTransaction)) {
    let input = locked_input(w, succeeds);
    w.body().collateral = vec![txin(COLLATERAL)];
    w.sub(&[], |sub| {
        // Before the input of the payer.
        sub.inputs.push(input);
        sub.witness_set.redeemers = vec![redeemer(RedeemerTag::Spend, 0)];
        edit(sub);
    });
}

fn provide(w: &mut World, succeeds: bool) {
    w.tx.witness_set.plutus_v4_scripts.push(script(succeeds));
}

type Edit = fn(&mut World, bool);

/// Every way to provide the script for a level that needs it, and every level that can run it.
const RUNS: [(&str, Edit); 9] = [
    ("a witness", |w, succeeds| {
        provide(w, succeeds);
        mint(w, succeeds);
    }),
    ("on an output it reads", |w, succeeds| {
        w.read(ScriptRef::PlutusV4(script(succeeds)));
        mint(w, succeeds);
    }),
    ("on an output it creates", |w, succeeds| {
        w.create_with(ScriptRef::PlutusV4(script(succeeds)));
        mint(w, succeeds);
    }),
    ("on the collateral return", |w, succeeds| {
        w.return_collateral_with(ScriptRef::PlutusV4(script(succeeds)));
        mint(w, succeeds);
    }),
    ("a guard that a sub requires", |w, succeeds| {
        provide(w, succeeds);
        w.body().guards = vec![key_cred(STAKER), Credential::Script(hash(succeeds))];
        w.signers.push(STAKER);
        w.redeem(RedeemerTag::Guarding);
        w.tx.witness_set.redeemers[0].index = 1;
        w.sub(&[], |sub| {
            let datum = Some(PlutusData::Integer(1.into()));
            let guard = Credential::Script(hash(succeeds));
            sub.required_top_level_guards = vec![(guard, datum)];
        });
    }),
    ("a witness of a sub for itself", |w, succeeds| {
        sub_that_runs(w, succeeds, |sub| {
            sub.witness_set.plutus_v4_scripts = vec![script(succeeds)];
        });
    }),
    ("a witness of the top level for a sub", |w, succeeds| {
        sub_that_runs(w, succeeds, |_| {});
        provide(w, succeeds);
    }),
    ("on an output that another sub creates", |w, succeeds| {
        sub_that_runs(w, succeeds, |_| {});
        w.sub(&[], |sub| {
            let created = output(key_cred(PAYER), 5 * ADA);
            let created = with_script(created, ScriptRef::PlutusV4(script(succeeds)));
            sub.outputs.push(created);
        });
    }),
    (
        "in a sub, after one that passes at the top",
        |w, succeeds| {
            provide(w, true);
            mint(w, true);
            if !succeeds {
                provide(w, false);
            }
            sub_that_runs(w, succeeds, |_| {});
        },
    ),
];

/// What both ways to judge `w` say, which must be the same: [`OK`], or a part of the refusal.
fn verdict(case: &str, w: &mut World, want: &str) {
    w.finish();
    let mempool = w.mempool();
    let block = w
        .clone_of_ledger_applies(BlockValidationMode::ValidateAll)
        .map_err(|e| format!("{e:?}"));
    for (way, verdict) in [("mempool", mempool), ("block", block)] {
        match verdict {
            Ok(()) => assert_eq!(want, OK, "{case}, {way}: accepted"),
            Err(e) => assert!(want != OK && e.contains(want), "{case}, {way}: {e}"),
        }
    }
}

/// UTXOS runs the scripts of all levels together and compares what they do with the one tag of the
/// transaction (`plutusScriptsWithContextDijkstraStAnnTx`, `UTxO.hs`; `Conway/Rules/Utxos.hs`).
#[test]
fn the_tag_says_what_the_scripts_of_every_level_do() {
    for (case, edit) in RUNS {
        for succeeds in [true, false] {
            for is_valid in [true, false] {
                let mut w = v4_world();
                edit(&mut w, succeeds);
                w.tx.is_valid = is_valid;
                w.finish();
                let mempool = w.mempool();
                let block = w.clone_of_ledger_applies(BlockValidationMode::ValidateAll);
                let agrees = succeeds == is_valid;
                let case = format!("{case}, succeeds: {succeeds}, tag: {is_valid}");
                assert_eq!(mempool.is_ok(), agrees, "{case}: {mempool:?}");
                assert_eq!(block.is_ok(), agrees, "{case}: {block:?}");
                if !agrees {
                    let refusal = format!("{block:?}");
                    let mismatch = "ValidationTagMismatch";
                    assert!(refusal.contains(mismatch), "{case}: {refusal}");
                }
            }
        }
    }
}

/// A transaction whose only failing script is that of a sub-transaction pays with the collateral
/// of the top level, and leaves the rest alone.
#[test]
fn a_script_that_fails_in_a_sub_costs_the_collateral() {
    for top_runs_one_too in [false, true] {
        let mut w = v4_world();
        if top_runs_one_too {
            provide(&mut w, true);
            mint(&mut w, true);
        }
        provide(&mut w, false);
        sub_that_runs(&mut w, false, |_| {});
        w.tx.is_valid = false;
        w.finish();
        w.block().unwrap();
        let utxo = &w.ledger.utxo.utxo_set;
        assert!(!utxo.contains(&txin(COLLATERAL)));
        for kept in [FUND, LOCKED, OF_SUB] {
            assert!(utxo.contains(&txin(kept)), "{kept:#x}");
        }
    }
}

/// A script that cannot be given its cost or its context rejects the transaction whatever the tag
/// says (`CollectErrors`).
#[test]
fn what_cannot_be_collected_is_refused_with_both_tags() {
    for is_valid in [true, false] {
        for (case, edit) in RUNS {
            let mut w = v4_world();
            w.params().cost_models.plutus_v4 = None;
            edit(&mut w, is_valid);
            w.tx.is_valid = is_valid;
            verdict(case, &mut w, "NoCostModel");
        }

        // `checkReferenceInputsNotDisjointFromInputs`, asked of a level for its own inputs.
        for (reads, want) in [
            (txin(LOCKED + u8::from(is_valid) * 0x10), "isjoint"),
            (txin(OF_SUB), "isjoint"),
            (txin(FUND), OK),
        ] {
            let mut w = v4_world();
            provide(&mut w, is_valid);
            sub_that_runs(&mut w, is_valid, |sub| sub.reference_inputs = vec![reads]);
            w.tx.is_valid = is_valid;
            verdict("a sub reads what is spent", &mut w, want);
            // It is reported with the failures that keep the scripts from running.
            if want != OK {
                w.balanced = false;
                w.body().outputs[0].value.coin.0 = 1;
                for want in [want, "utput"] {
                    verdict("and an output has too little", &mut w, want);
                }
            }
        }

        // Pointers are gone from the context of PlutusV4, not from the ledger.
        for at_the_top in [true, false] {
            let mut w = v4_world();
            provide(&mut w, is_valid);
            sub_that_runs(&mut w, is_valid, |sub| {
                if !at_the_top {
                    sub.outputs.push(pointer_output(5 * ADA));
                }
            });
            if at_the_top {
                w.body().outputs.push(pointer_output(5 * ADA));
            }
            w.tx.is_valid = is_valid;
            let want = if at_the_top { OK } else { "Pointer" };
            verdict("an output with a pointer", &mut w, want);
        }
    }
}

/// `toPlutusArgs` (`Dijkstra/TxInfo.hs`) looks at the other levels for a guard of the top level
/// alone. An output with a pointer in a sub that runs nothing stops that guard, and no other
/// script.
#[test]
fn only_a_guard_of_the_top_level_needs_what_the_subs_show() {
    for (guarded, want) in [("the top", "Pointer"), ("a sub", OK)] {
        let mut w = v4_world();
        provide(&mut w, true);
        w.body().collateral = vec![txin(COLLATERAL)];
        let guard = Credential::Script(hash(true));
        if guarded == "the top" {
            w.body().guards = vec![guard];
            w.redeem(RedeemerTag::Guarding);
            w.sub(&[], |_| {});
        } else {
            w.sub(&[], |sub| {
                sub.guards = vec![guard];
                sub.witness_set.redeemers = vec![redeemer(RedeemerTag::Guarding, 0)];
            });
        }
        w.sub(&[], |sub| sub.outputs.push(pointer_output(5 * ADA)));
        verdict(guarded, &mut w, want);
    }
}

/// The first slot without a known time.
const HORIZON: u64 = 50;

/// What is told of an interval that ends past the forecast: of the top level, of the first
/// sub-transaction, and whether the scripts cannot be given a context either.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct PastTheForecast {
    top: bool,
    sub: bool,
    context: bool,
}

/// A level is asked for the time of its own end when it has redeemers itself
/// (`validateOutsideForecast`, cardano-ledger 12.0.1 `Dijkstra/Rules/Utxo.hs` L309-322; for the top
/// at L364, for a sub at `SubUtxo.hs` L239), and the context of its scripts has its own interval
/// (`Dijkstra/TxInfo.hs` L596). Only a guard of the top level is shown every sub, and the
/// intersection of all intervals (L842-892). That ends where one of them ends, which was
/// translated before it, so it has no failure of its own.
///
/// The tag of the transaction changes nothing: both rules ask before they look at it, and the
/// contexts are made for scripts that are to fail too (`babbageEvalScriptsTxInvalid`,
/// `Babbage/Rules/Utxos.hs` L201-206).
#[test]
fn every_level_is_asked_for_the_time_of_its_own_end() {
    const NOTHING: PastTheForecast = PastTheForecast {
        top: false,
        sub: false,
        context: false,
    };
    const OF_TOP: PastTheForecast = PastTheForecast {
        top: true,
        context: true,
        ..NOTHING
    };
    const OF_SUB: PastTheForecast = PastTheForecast {
        sub: true,
        context: true,
        ..NOTHING
    };
    const CONTEXT: PastTheForecast = PastTheForecast {
        context: true,
        ..NOTHING
    };
    const BOTH: PastTheForecast = PastTheForecast {
        top: true,
        sub: true,
        context: true,
    };
    // Who runs a script, and what is told when the end of the top level, of the sub, and of both is
    // past the forecast.
    let cases: [(&str, [PastTheForecast; 3]); 6] = [
        ("nobody", [NOTHING; 3]),
        ("the top", [OF_TOP, NOTHING, OF_TOP]),
        ("the sub", [NOTHING, OF_SUB, OF_SUB]),
        ("both", [OF_TOP, OF_SUB, BOTH]),
        ("a guard", [OF_TOP, CONTEXT, OF_TOP]),
        ("a guard and the sub", [OF_TOP, OF_SUB, BOTH]),
    ];
    let nears = [None, Some(SlotNo(HORIZON - 1))];
    for (is_valid, near) in [true, false]
        .into_iter()
        .flat_map(|v| nears.map(|n| (v, n)))
    {
        for (who, want) in cases {
            if who == "nobody" && !is_valid {
                // No script fails.
                continue;
            }
            let far = Some(SlotNo(HORIZON));
            for (ends, want) in [
                ((near, near), NOTHING),
                ((far, near), want[0]),
                ((near, far), want[1]),
                ((far, far), want[2]),
            ] {
                let mut w = v4_world();
                if who != "nobody" {
                    provide(&mut w, is_valid);
                }
                if ["the top", "both"].contains(&who) {
                    mint(&mut w, is_valid);
                }
                if who.starts_with("a guard") {
                    w.body().guards = vec![Credential::Script(hash(is_valid))];
                    w.redeem(RedeemerTag::Guarding);
                }
                if ["the sub", "both", "a guard and the sub"].contains(&who) {
                    sub_that_runs(&mut w, is_valid, |_| {});
                } else {
                    w.sub(&[], |_| {});
                }
                w.tx.is_valid = is_valid;
                w.body().ttl = ends.0;
                w.body().sub_transactions[0].ttl = ends.1;
                w.finish();
                w.ledger.slot_config = w.ledger.slot_config.with_safe_zone_horizon(HORIZON);
                w.ledger.phase2_apply_horizon = Some(HORIZON);
                let case = format!("{who} runs, tag: {is_valid}, ends {ends:?}");
                let refusal = w.mempool().err().unwrap_or_default();
                let sub = w.tx.body.sub_transactions[0].tx_id.to_hex();
                let in_sub = refusal.contains(&format!("{sub}: OutsideForecast: "));
                let told = PastTheForecast {
                    top: refusal.matches("OutsideForecast: ").count() > usize::from(in_sub),
                    sub: in_sub,
                    context: refusal.contains("time translation past horizon"),
                };
                assert_eq!(told, want, "{case}: {refusal}");
                assert_eq!(refusal.is_empty(), want == NOTHING, "{case}: {refusal}");
                // A block is refused as soon as one check fails, and so is an endorser block.
                let block = w.clone_of_ledger_applies(BlockValidationMode::ValidateAll);
                assert_eq!(block.is_ok(), want == NOTHING, "{case}: {block:?}");
                let vote = w.before_a_vote(Some(HORIZON));
                assert_eq!(vote.is_ok(), want == NOTHING, "{case}, a vote: {vote:?}");
                let names_it = format!("{vote:?}").contains("OutsideForecast");
                assert_eq!(names_it, want.top || want.sub, "{case}, a vote: {vote:?}");
            }
        }
    }
}

/// `checkReferenceInputsNotDisjointFromInputs` is a step of the translation, and a guard of the top
/// level has every sub translated, also one that runs nothing. Without a guard nobody asks.
#[test]
fn a_guard_of_the_top_level_needs_disjoint_inputs_in_every_sub() {
    let overlapping = |sub: &mut SubTransaction| sub.reference_inputs = sub.inputs.clone();
    for is_valid in [true, false] {
        for (guarded, overlaps, want) in [
            (true, true, "isjoint"),
            (true, false, OK),
            (false, true, OK),
        ] {
            let mut w = v4_world();
            provide(&mut w, is_valid);
            if guarded {
                w.body().guards = vec![Credential::Script(hash(is_valid))];
                w.redeem(RedeemerTag::Guarding);
            } else {
                mint(&mut w, is_valid);
            }
            w.sub(&[], |_| {});
            w.sub(&[], |sub| {
                if overlaps {
                    overlapping(sub);
                }
            });
            w.tx.is_valid = is_valid;
            let case = format!("a guard: {guarded}, an overlap: {overlaps}, tag: {is_valid}");
            verdict(&case, &mut w, want);
        }
    }
}

/// The evaluator refuses PlutusV1 to V3 in a sub by itself, whatever phase 1 has found.
#[test]
fn the_evaluator_runs_no_old_script_in_a_sub() {
    let mut w = v4_world();
    let mut locked = output(Credential::Script(v3_hash(true)), 50 * ADA);
    locked.datum = OutputDatum::InlineDatum {
        data: PlutusData::Integer(0.into()),
        raw_cbor: None,
    };
    w.ledger.utxo.utxo_set.insert(txin(LOCKED), locked);
    w.tx.witness_set.plutus_v3_scripts = vec![v3(true)];
    w.sub(&[], |sub| {
        sub.inputs.push(txin(LOCKED));
        sub.witness_set.redeemers = vec![redeemer(RedeemerTag::Spend, 0)];
    });
    w.finish();
    let models = w.ledger.epochs.protocol_params.cost_models.to_cbor();
    let result = dugite_ledger::plutus::evaluate_plutus_scripts(
        &w.tx,
        &w.ledger.utxo.utxo_set,
        models.as_deref(),
        (10_000_000_000, 14_000_000),
        &w.ledger.slot_config,
        12,
    );
    let error = format!("{:?}", result.unwrap_err());
    assert!(error.contains("UnsupportedScriptInSubTx"), "{error}");
}

/// `hasExactSetOfRedeemers` of each level (`Rules/SubUtxow.hs` L250), with the scripts of all.
#[test]
fn a_sub_has_exactly_its_redeemers() {
    type Edit = fn(&mut SubTransaction);
    let cases: [(&str, &str, Edit); 3] = [
        ("none", "edeemer", |sub| {
            sub.witness_set.redeemers.clear();
        }),
        ("one for another input", "xtra redeemer", |sub| {
            let more = redeemer(RedeemerTag::Spend, 1);
            sub.witness_set.redeemers.push(more);
        }),
        (
            "one for a guard that is not there",
            "xtra redeemer",
            |sub| {
                let more = redeemer(RedeemerTag::Guarding, 0);
                sub.witness_set.redeemers.push(more);
            },
        ),
    ];
    for (case, want, edit) in cases {
        for is_valid in [true, false] {
            let mut w = v4_world();
            provide(&mut w, is_valid);
            sub_that_runs(&mut w, is_valid, edit);
            w.tx.is_valid = is_valid;
            verdict(case, &mut w, want);
        }
    }
}

/// `missingRequiredDatums` of each level (`Rules/SubUtxow.hs` L240), with the scripts of all: what a
/// Plutus script locks with the hash of a datum is spent with that datum.
#[test]
fn a_sub_has_the_datum_of_what_it_spends() {
    let datum = PlutusData::Integer(7.into());
    let hash_of_datum = blake2b_256(&dugite_serialization::encode_plutus_data(&datum));
    for (case, want, given) in [
        ("its datum", OK, vec![datum.clone()]),
        ("none", "atum", vec![]),
        (
            "one more",
            "atum",
            vec![datum.clone(), PlutusData::Integer(8.into())],
        ),
    ] {
        let mut w = v4_world();
        provide(&mut w, true);
        sub_that_runs(&mut w, true, |sub| sub.witness_set.plutus_data = given);
        let input = w.tx.body.sub_transactions[0].inputs[1].clone();
        let mut locked = output(Credential::Script(hash(true)), 50 * ADA);
        locked.datum = OutputDatum::DatumHash(hash_of_datum);
        w.ledger.utxo.utxo_set.insert(input, locked);
        verdict(case, &mut w, want);
    }
}

/// `mkScriptIntegrity` of each level counts the languages of the scripts that the level runs
/// (`dsastPlutusLanguagesUsed`, `Dijkstra.hs` L160-268): not those it only carries for another.
#[test]
fn the_integrity_hash_is_of_the_scripts_a_level_runs() {
    let integrity = |w: &World, wits: &TransactionWitnessSet, languages: &[u8]| {
        Some(dugite_serialization::compute_script_integrity_hash(
            &wits.redeemers,
            &wits.plutus_data,
            &w.ledger.epochs.protocol_params.cost_models,
            languages,
            None,
            None,
            true,
        ))
    };
    for (languages, want) in [
        (&[4][..], OK),
        (&[], "Script data hash"),
        (&[3, 4], "Script data hash"),
    ] {
        // Of a sub, which takes the script from the top level.
        let mut w = v4_world();
        provide(&mut w, true);
        sub_that_runs(&mut w, true, |_| {});
        let hash_of_sub = integrity(&w, &w.tx.body.sub_transactions[0].witness_set, languages);
        w.body().sub_transactions[0].script_data_hash = hash_of_sub;
        verdict("a sub", &mut w, want);

        // Of the top level, where only a guard runs.
        let mut w = v4_world();
        RUNS[4].1(&mut w, true);
        w.languages = languages.to_vec();
        verdict("a guard", &mut w, want);
    }
    // The top level has a datum that it may have, and the script of the sub: no language is its
    // own.
    for (languages, want) in [(&[][..], OK), (&[4], "Script data hash")] {
        let mut w = v4_world();
        provide(&mut w, true);
        sub_that_runs(&mut w, true, |_| {});
        let datum = PlutusData::Integer(7.into());
        let bytes = dugite_serialization::encode_plutus_data(&datum);
        w.body().outputs[0].datum = OutputDatum::DatumHash(blake2b_256(&bytes));
        w.tx.witness_set.plutus_data = vec![datum];
        let hash_of_top = integrity(&w, &w.tx.witness_set, languages);
        w.body().script_data_hash = hash_of_top;
        verdict("a witness for a sub", &mut w, want);
    }
}

/// `mkScriptIntegrity` (`Alonzo/Tx.hs` L471-494) is `SNothing` for a level without redeemers, without
/// datums and with no language of its own, and a hash is then one too many. The scripts it carries
/// for another level and those on the outputs it reads are not its own.
#[test]
fn a_level_that_runs_nothing_has_no_integrity_hash() {
    let empty = TransactionWitnessSet::default();
    let cases: [(&str, Edit); 3] = [
        ("nothing else", |w, _| {
            let first = &mut w.body().sub_transactions[0];
            first.witness_set.plutus_v4_scripts = vec![script(true)];
        }),
        ("a script on an output it reads", |w, at_the_top| {
            if at_the_top {
                w.read(ScriptRef::PlutusV4(script(true)));
            } else {
                let mut read = output(key_cred(PAYER), 5 * ADA);
                read.script_ref = Some(ScriptRef::PlutusV4(script(true)));
                w.ledger.utxo.utxo_set.insert(txin(READ), read);
                let last = w.body().sub_transactions.last_mut().unwrap();
                last.reference_inputs = vec![txin(READ)];
            }
        }),
        ("a script for another level", |w, at_the_top| {
            let wits = if at_the_top {
                &mut w.tx.witness_set
            } else {
                &mut w.body().sub_transactions.last_mut().unwrap().witness_set
            };
            wits.plutus_v4_scripts = vec![script(true)];
        }),
    ];
    for (case, edit) in cases {
        for at_the_top in [true, false] {
            let world = || {
                let mut w = v4_world();
                sub_that_runs(&mut w, true, |_| {});
                w.sub(&[], |_| {});
                edit(&mut w, at_the_top);
                w
            };
            let case = format!("{case}, at the top: {at_the_top}");
            verdict(&case, &mut world(), OK);
            for languages in [&[][..], &[4]] {
                let mut w = world();
                let hash = dugite_serialization::compute_script_integrity_hash(
                    &empty.redeemers,
                    &empty.plutus_data,
                    &w.ledger.epochs.protocol_params.cost_models,
                    languages,
                    None,
                    None,
                    true,
                );
                for made_up in [hash, txin(1).transaction_id] {
                    let body = w.body();
                    if at_the_top {
                        body.script_data_hash = Some(made_up);
                    } else {
                        let last = body.sub_transactions.last_mut().unwrap();
                        last.script_data_hash = Some(made_up);
                    }
                    verdict(&case, &mut w, "cript");
                }
            }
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
