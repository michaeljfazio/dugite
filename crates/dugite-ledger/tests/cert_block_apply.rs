//! Every transaction of a block is judged against the registries the ones before it left
//! (LEDGERS folds LEDGER over the block, cardano-ledger `Shelley/Rules/Ledgers.hs`), and a block
//! full of such transactions applies in well under a slot.

#[path = "common/cert_block.rs"]
mod cert_block;
use cert_block::*;

use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;

const D: i64 = DEPOSIT as i64;
const R: i64 = REWARD as i64;

fn reg_drep(i: u32) -> Certificate {
    Certificate::RegDRep {
        credential: cred(i),
        deposit: Lovelace(DEPOSIT),
        anchor: None,
    }
}

fn unreg_drep(i: u32) -> Certificate {
    Certificate::UnregDRep {
        credential: cred(i),
        refund: Lovelace(DEPOSIT),
    }
}

fn delegate_vote(i: u32, drep: DRep) -> Certificate {
    Certificate::VoteDelegation {
        credential: cred(i),
        drep,
    }
}

fn withdraw(i: u32, who: u32) -> Transaction {
    tx(i, &[who], R, |b| {
        b.withdrawals.insert(account(who), Lovelace(REWARD));
    })
}

fn vote_as(i: u32, signer: u32, voter: Voter, action: GovActionId) -> Transaction {
    tx(i, &[signer], 0, |b| {
        b.voting_procedures = ballot(voter, action)
    })
}

/// Txs of one block, and the failure of the last one (`None`: the block applies). Submitters
/// 20.. pay; 50.. are credentials the ledger does not know.
type Case = (&'static str, Vec<Transaction>, Option<&'static str>);

fn cases() -> Vec<Case> {
    let hot = Voter::ConstitutionalCommittee(cred(60));
    let proposing = || {
        tx(20, &[], -D, |b| {
            b.proposal_procedures = vec![proposal(new_member(50))]
        })
    };
    let proposed = GovActionId {
        transaction_id: proposing().hash,
        action_index: 0,
    };
    let resign = |i| {
        let cold_credential = cred(2);
        let anchor = None;
        certs(
            i,
            &[2],
            0,
            vec![Certificate::CommitteeColdResign {
                cold_credential,
                anchor,
            }],
        )
    };
    let leave = |i, who| {
        tx(i, &[who], R + D, |b| {
            b.withdrawals.insert(account(who), Lovelace(REWARD));
            b.certificates = vec![Certificate::ConwayStakeDeregistration {
                credential: cred(who),
                refund: Lovelace(DEPOSIT),
            }];
        })
    };
    vec![
        (
            "a DRep registers, then leaves",
            vec![
                certs(20, &[50], -D, vec![reg_drep(50)]),
                certs(21, &[50], D, vec![unreg_drep(50)]),
            ],
            None,
        ),
        (
            "a DRep registers twice",
            vec![
                certs(20, &[50], -D, vec![reg_drep(50)]),
                certs(21, &[50], -D, vec![reg_drep(50)]),
            ],
            Some("DRepAlreadyRegistered"),
        ),
        (
            "a DRep leaves twice",
            vec![
                certs(20, &[3], D, vec![unreg_drep(3)]),
                certs(21, &[3], D, vec![unreg_drep(3)]),
            ],
            Some("DRepNotRegistered"),
        ),
        (
            "a delegation to a DRep that has left",
            vec![
                certs(20, &[3], D, vec![unreg_drep(3)]),
                certs(21, &[2], 0, vec![delegate_vote(2, drep(3))]),
            ],
            Some("DRepNotRegistered"),
        ),
        (
            "a withdrawal by an account whose DRep has left",
            vec![certs(20, &[0], D, vec![unreg_drep(0)]), withdraw(21, 2)],
            Some("WdrlNotDelegatedToDRep"),
        ),
        (
            "the same, delegated again in between",
            vec![
                certs(20, &[0], D, vec![unreg_drep(0)]),
                certs(21, &[2], 0, vec![delegate_vote(2, DRep::Abstain)]),
                withdraw(22, 2),
            ],
            None,
        ),
        (
            "a withdrawal by an account that moved away before its DRep left",
            vec![
                certs(20, &[2], 0, vec![delegate_vote(2, drep(3))]),
                certs(21, &[0], D, vec![unreg_drep(0)]),
                withdraw(22, 2),
            ],
            None,
        ),
        (
            "a withdrawal, twice",
            vec![withdraw(20, 2), withdraw(21, 2)],
            Some("Withdrawal"),
        ),
        (
            "a delegation by an account that has left",
            vec![
                leave(20, 2),
                certs(21, &[2], 0, vec![delegate_vote(2, DRep::Abstain)]),
            ],
            Some("NotRegistered"),
        ),
        (
            "an account that left, returned and has no delegation",
            vec![
                leave(20, 2),
                certs(
                    21,
                    &[2],
                    -D,
                    vec![Certificate::ConwayStakeRegistration {
                        credential: cred(2),
                        deposit: Lovelace(DEPOSIT),
                    }],
                ),
                tx(22, &[2], 0, |b| {
                    b.withdrawals.insert(account(2), Lovelace(0));
                }),
            ],
            Some("WdrlNotDelegatedToDRep"),
        ),
        (
            "a stake delegation to a pool registered before it",
            vec![
                certs(20, &[50], -D, vec![pool(50, vrf(50_000))]),
                certs(
                    21,
                    &[2],
                    0,
                    vec![Certificate::StakeDelegation {
                        credential: cred(2),
                        pool_hash: key_hash(50),
                    }],
                ),
            ],
            None,
        ),
        (
            "a second pool with the VRF key of a new one",
            vec![
                certs(20, &[50], -D, vec![pool(50, vrf(50_000))]),
                certs(21, &[51], -D, vec![pool(51, vrf(50_000))]),
            ],
            Some("VRFKeyHashAlreadyRegistered"),
        ),
        (
            "a new pool with the VRF key another one is moving to",
            vec![
                certs(20, &[3], 0, vec![pool(3, vrf(50_000))]),
                certs(21, &[51], -D, vec![pool(51, vrf(50_000))]),
            ],
            Some("VRFKeyHashAlreadyRegistered"),
        ),
        (
            "a new pool with the VRF key another one is moving from",
            vec![
                certs(20, &[3], 0, vec![pool(3, vrf(50_000))]),
                certs(21, &[51], -D, vec![pool(51, vrf(3))]),
            ],
            Some("VRFKeyHashAlreadyRegistered"),
        ),
        (
            "a new pool with a VRF key another one changed its mind about",
            vec![
                certs(20, &[3], 0, vec![pool(3, vrf(50_000))]),
                certs(21, &[3], 0, vec![pool(3, vrf(50_001))]),
                certs(22, &[51], -D, vec![pool(51, vrf(50_000))]),
            ],
            None,
        ),
        (
            "a vote with a hot key authorised before it",
            vec![
                certs(20, &[2], 0, vec![hot_key(2, 60)]),
                vote_as(21, 60, hot.clone(), live(0)),
            ],
            None,
        ),
        (
            "a vote with a hot key whose member has resigned",
            vec![
                certs(20, &[2], 0, vec![hot_key(2, 60)]),
                resign(21),
                vote_as(22, 60, hot.clone(), live(0)),
            ],
            Some("VotersDoNotExist"),
        ),
        (
            "a vote with a hot key that has been replaced",
            vec![
                certs(20, &[2], 0, vec![hot_key(2, 60)]),
                certs(21, &[2], 0, vec![hot_key(2, 61)]),
                vote_as(22, 60, hot, live(0)),
            ],
            Some("VotersDoNotExist"),
        ),
        (
            "a hot key for a member that has resigned",
            vec![resign(20), certs(21, &[2], 0, vec![hot_key(2, 60)])],
            Some("Resigned"),
        ),
        (
            "a hot key for a member proposed before it",
            vec![proposing(), certs(21, &[50], 0, vec![hot_key(50, 60)])],
            None,
        ),
        (
            "a hot key for a member nobody proposed",
            vec![certs(21, &[50], 0, vec![hot_key(50, 60)])],
            Some("ommittee"),
        ),
        (
            "a vote on a proposal made before it",
            vec![
                proposing(),
                vote_as(21, 3, Voter::DRep(cred(3)), proposed.clone()),
            ],
            None,
        ),
        (
            "a vote on a proposal nobody made",
            vec![vote_as(21, 3, Voter::DRep(cred(3)), proposed)],
            Some("GovActionsDoNotExist"),
        ),
    ]
}

#[test]
fn a_tx_is_judged_against_the_registries_the_earlier_ones_left() {
    let small = ledger(Size::uniform(50));
    let mut wrong = Vec::new();
    for (what, mut txs, failure) in cases() {
        let verdict = apply(&mut small.clone(), txs.clone());
        println!("{what}: {verdict:?}");
        let last = txs.pop().unwrap();
        match (failure, verdict) {
            (None, Ok(())) => {}
            (Some(why), Err(e)) => {
                let e = format!("{e:?}");
                if !(e.contains(why) && e.contains(&last.hash.to_hex())) {
                    wrong.push(format!("{what}: refused for another reason: {e}"));
                }
                if let Err(e) = apply(&mut small.clone(), txs) {
                    wrong.push(format!("{what}: refused before the last tx: {e:?}"));
                }
            }
            (want, got) => wrong.push(format!("{what}: want {want:?}, got {got:?}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// `cargo nextest run --release -p dugite-ledger --run-ignored only -E 'test(full_block_cost)' --no-capture`
#[test]
#[ignore = "a measurement on 1.4M accounts, meaningful in release only"]
fn full_block_cost_on_a_mainnet_sized_ledger() {
    // The number of the smallest txs of each kind that fill `maxBlockBodySize`.
    let full = |name: &str| match name {
        "payment" => 447,
        "withdrawal" => 375,
        "DRep unregistration" => 366,
        "stake deregistration" => 317,
        "vote" => 326,
        "proposal" | "committee proposal" => 306,
        "pool re-registration" => 258,
        _ => 372,
    };
    let known = 450;
    let mut ls = ledger(Size {
        submitters: known,
        accounts: 1_400_000,
        drep_delegations: 800_000,
        largest_drep: 300_000,
        dreps: 1_500,
        pools: 3_000,
        proposals: 50,
    });
    apply(&mut ls, vec![]).unwrap();
    for (name, make) in KINDS {
        let txs: Vec<_> = (0..full(name)).map(make).collect();
        let n = txs.len();
        let mut times: Vec<_> = (0..3)
            .map(|_| {
                let mut ls = ls.clone();
                let txs = txs.clone();
                let start = std::time::Instant::now();
                apply(&mut ls, txs).unwrap_or_else(|e| panic!("{name}: {e}"));
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!("APPLY {name:<36} n={n:<4} {:>8.1} ms", times[1]);
    }
}
