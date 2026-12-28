//! The guards of a Dijkstra transaction (body key 14) that are scripts, and the guards it requires
//! of its top level (key 24), judged as the mempool does it and as a transaction of a block. In a
//! Conway transaction key 14 holds key hashes only, and there is no key 24.
//!
//! The cases marked "Imp" are those of the ledger's own tests (cardano-ledger 12.0.1,
//! `eras/dijkstra/impl/testlib/Test/Cardano/Ledger/Dijkstra/Imp/UtxowSpec.hs`); their verdicts are
//! the expected ones here. Those with sub-transactions are in `dijkstra_sub_transactions.rs`.

#[path = "common/dijkstra_world.rs"]
mod dijkstra_world;

use dijkstra_world::*;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash28;
use dugite_primitives::transaction::*;

/// As the decoder gives them: a key that guards is a required signer too.
fn guard(w: &mut World, guards: &[Credential]) {
    for guard in guards {
        if let Credential::VerificationKey(hash) = guard {
            let signers = &mut w.body().required_signers;
            signers.push(hash.to_hash32_padded());
        }
        w.body().guards.push(guard.clone());
    }
}

fn script(script: &NativeScript) -> Credential {
    Credential::Script(hash_of(script))
}

fn witness(w: &mut World, script: &NativeScript) {
    let scripts = &mut w.tx.witness_set.native_scripts;
    scripts.push(script.clone());
}

/// Also spend an output that `script` locks, with its witness.
fn spend(w: &mut World, script: &NativeScript) {
    w.spend_locked_by(hash_of(script));
    witness(w, script);
}

fn require(w: &mut World, guard: Credential, datum: Option<i64>) {
    let datum = datum.map(|n| PlutusData::Integer(n.into()));
    w.body().required_top_level_guards.push((guard, datum));
}

fn requires(guard: Credential) -> NativeScript {
    NativeScript::RequireGuard(guard)
}

const FAILS: &str = "Native script";
const MISSING: &str = "Missing script witness";

/// Imp: "Spending inputs locked by script requiring a keyhash guard".
#[test]
fn a_script_can_require_a_key_to_guard() {
    let locks = requires(key_cred(OWNER));
    judge_new("no guard", FAILS, |w| spend(w, &locks));
    judge_new("the guard", OK, |w| {
        spend(w, &locks);
        guard(w, &[key_cred(OWNER)]);
        w.signers.push(OWNER);
    });
    // A signature alone is not a guard, and a guard has to sign.
    judge_new("signs only", FAILS, |w| {
        spend(w, &locks);
        w.signers.push(OWNER);
    });
    judge_new("does not sign", "required signer", |w| {
        spend(w, &locks);
        guard(w, &[key_cred(OWNER)]);
    });
}

/// Imp: "A native script required as guard needs to be witnessed", "A failing native script
/// required as guard results in a predicate failure".
#[test]
fn a_script_that_guards_is_provided_and_holds() {
    for holds in [true, false] {
        let guards = native(holds);
        let locks = requires(script(&guards));
        judge_new("no guard", FAILS, |w| spend(w, &locks));
        judge_new("not provided", MISSING, |w| {
            spend(w, &locks);
            guard(w, &[script(&guards)]);
        });
        judge_new("provided", if holds { OK } else { FAILS }, |w| {
            spend(w, &locks);
            guard(w, &[script(&guards)]);
            witness(w, &guards);
        });
        // Nothing asks for it, and it is a guard all the same.
        judge_new("alone", if holds { OK } else { FAILS }, |w| {
            guard(w, &[script(&guards)]);
            witness(w, &guards);
        });
    }
    // Any script that can be a witness: here one that is read, and one that is created.
    judge_new("read", OK, |w| {
        guard(w, &[script(&native(true))]);
        w.read(ScriptRef::native(native(true)));
    });
    judge_new("created", OK, |w| {
        guard(w, &[script(&native(true))]);
        w.create_with(ScriptRef::native(native(true)));
    });
    judge_new("read and a witness", "Extraneous", |w| {
        guard(w, &[script(&native(true))]);
        w.read(ScriptRef::native(native(true)));
        witness(w, &native(true));
    });
    judge_new("no guard and a witness", "Extraneous", |w| {
        witness(w, &native(true));
    });
}

/// Imp: "A redundant guard is ignored".
#[test]
fn a_guard_that_nothing_requires_is_ignored() {
    judge_new("a redundant guard", OK, |w| {
        guard(w, &[key_cred(OWNER)]);
        w.signers.push(OWNER);
    });
}

/// Imp: "Nested RequiredGuard scripts".
#[test]
fn a_script_that_guards_can_require_another_guard() {
    let guards = requires(key_cred(OWNER));
    let locks = requires(script(&guards));
    judge_new("no guards", FAILS, |w| spend(w, &locks));
    judge_new("both guards", OK, |w| {
        spend(w, &locks);
        guard(w, &[script(&guards), key_cred(OWNER)]);
        witness(w, &guards);
        w.signers.push(OWNER);
    });
    judge_new("the first only", FAILS, |w| {
        spend(w, &locks);
        guard(w, &[script(&guards)]);
        witness(w, &guards);
    });
}

/// The tag of a transaction that fails phase 2 changes nothing: UTXOW runs for both.
#[test]
fn a_phase_2_invalid_transaction_has_its_guards_too() {
    let guards = [key_cred(OWNER)];
    judge_new("the key signs", OK, |w| {
        guard(w, &guards);
        w.signers.push(OWNER);
        w.phase_2_invalid();
    });
    judge_new("the key does not", "required signer", |w| {
        guard(w, &guards);
        w.phase_2_invalid();
    });
    judge_new("a required guard", "MissingRequiredGuards", |w| {
        require(w, key_cred(OWNER), None);
        w.phase_2_invalid();
    });
}

const MISSING_GUARD: &str = "MissingRequiredGuards";
const MALFORMED: &str = "MalformedGuardDatums";

/// Imp: "A top-level required guard absent from the guards set is a predicate failure".
#[test]
fn a_required_guard_is_a_guard() {
    judge_new("no guard", MISSING_GUARD, |w| {
        require(w, key_cred(OWNER), None);
    });
    judge_new("another guard", MISSING_GUARD, |w| {
        require(w, key_cred(OWNER), None);
        guard(w, &[key_cred(STAKER)]);
        w.signers.push(STAKER);
    });
    judge_new("the guard", OK, |w| {
        require(w, key_cred(OWNER), None);
        guard(w, &[key_cred(STAKER), key_cred(OWNER)]);
        w.signers.extend([STAKER, OWNER]);
    });
    // The same hash is another credential when it is a script's.
    judge_new("a script of that hash", MISSING_GUARD, |w| {
        require(w, Credential::Script(key_hash(OWNER)), None);
        guard(w, &[key_cred(OWNER)]);
        w.signers.push(OWNER);
    });
}

/// Imp: "A key-hash guard carrying a datum is a predicate failure", "A native-script guard
/// carrying a datum is a predicate failure".
#[test]
fn only_a_plutus_script_takes_a_datum() {
    for (datum, verdict) in [(Some(7), MALFORMED), (None, OK)] {
        judge_new("a key", verdict, |w| {
            require(w, key_cred(OWNER), datum);
            guard(w, &[key_cred(OWNER)]);
            w.signers.push(OWNER);
        });
        judge_new("a native script", verdict, |w| {
            require(w, script(&native(true)), datum);
            guard(w, &[script(&native(true))]);
            witness(w, &native(true));
        });
    }
}

fn refusals(edit: impl Fn(&mut World)) -> String {
    let mut world = World::new(Era::Dijkstra);
    edit(&mut world);
    world.finish();
    world.mempool().unwrap_err()
}

/// Imp: "A Plutus-script guard's datum presence is validated". It is refused with a datum too: no
/// script before PlutusV4 runs beside a script that guards.
#[test]
fn a_plutus_script_needs_its_datum() {
    let guards = Credential::Script(v3_hash(true));
    for datum in [None, Some(7)] {
        let refused = refusals(|w| {
            require(w, guards.clone(), datum);
            guard(w, std::slice::from_ref(&guards));
            w.tx.witness_set.plutus_v3_scripts.push(v3(true));
        });
        assert_eq!(refused.contains(MALFORMED), datum.is_none(), "{refused}");
    }
    // Nobody can say what a script that is not provided is.
    let unknown = Credential::Script(Hash28::from_bytes([9; 28]));
    for datum in [None, Some(7)] {
        let refused = refusals(|w| require(w, unknown.clone(), datum));
        assert!(!refused.contains(MALFORMED), "{refused}");
        assert!(refused.contains(MISSING_GUARD), "{refused}");
    }
}

/// `guardDijkstraFeaturesForPlutusV1toV3` (`TxInfo.hs:436-489`), and `hasExactSetOfRedeemers` for
/// the Guarding purpose, whose index counts every guard (`UTxO.hs:241-245`).
#[test]
fn no_script_before_plutus_v4_guards() {
    let plutus = Credential::Script(v3_hash(true));
    let v3_guards = |w: &mut World| {
        guard(w, &[key_cred(OWNER), plutus.clone()]);
        w.signers.push(OWNER);
        w.tx.witness_set.plutus_v3_scripts.push(v3(true));
    };
    judge_new("no redeemer", "Missing", v3_guards);
    // Provided by an output, so that no Plutus script is among the witnesses.
    judge_new("no redeemer, read", "Missing", |w| {
        guard(w, std::slice::from_ref(&plutus));
        w.read(ScriptRef::PlutusV3(v3(true)));
    });
    for (index, verdict) in [(1, "GuardScriptHashesNotSupported"), (0, "Extra")] {
        judge_new("a redeemer", verdict, |w| {
            v3_guards(w);
            w.redeem(RedeemerTag::Guarding);
            w.tx.witness_set.redeemers[0].index = index;
        });
    }
    judge_new(
        "beside a native guard",
        "GuardScriptHashesNotSupported",
        |w| {
            guard(w, &[script(&native(true))]);
            witness(w, &native(true));
            w.mint_with_v3(true);
        },
    );
    judge_new("beside a key", OK, |w| {
        guard(w, &[key_cred(OWNER)]);
        w.signers.push(OWNER);
        w.mint_with_v3(true);
    });
    let unsupported = "RequiredTopLevelGuardsNotSupported";
    judge_new("beside a required guard", unsupported, |w| {
        require(w, key_cred(OWNER), None);
        guard(w, &[key_cred(OWNER)]);
        w.signers.push(OWNER);
        w.mint_with_v3(true);
    });
}

/// A native script has no redeemer.
#[test]
fn a_native_guard_with_a_redeemer_is_refused() {
    judge_new("a redeemer", "xtra", |w| {
        guard(w, &[script(&native(true))]);
        witness(w, &native(true));
        w.redeem(RedeemerTag::Guarding);
    });
}
