//! The mempool's validation timeouts through the one admission loop every submission path runs
//! ([`crate::admit_when_room`]): Haskell's `doAddTx`, ouroboros-consensus release-5.4.0.1
//! `Mempool/Update.hs` L240-310, with the oracle of `Test/Consensus/Mempool.hs` L1302-1387
//! (`prop_Mempool_timeout`).
//!
//! The validator is a stub that reports how long its judgement took, so no test sleeps or reads
//! a wall clock; the node's own validator is timed against an injected clock in
//! `dugite-node`'s `mempool_timeout_tests`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::{
    admit_when_room, AdmissionBlock, AdmissionState, AdmissionTurn, AdmitError, BoxFuture,
    JudgementTiming, MempoolCharge, MempoolTimeoutConfig, TimedJudgement, TxValidationError,
    TxValidator,
};

const DIJKSTRA: u16 = 7;
const CONWAY: u16 = 6;
const BABBAGE: u16 = 5;
const TX_ID: [u8; 32] = [0xab; 32];

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// 1 s soft, 1.5 s hard, 5 s capacity: the node's defaults.
fn defaults() -> MempoolTimeoutConfig {
    MempoolTimeoutConfig::default()
}

#[derive(Clone)]
enum Verdict {
    Valid,
    LedgerRejects,
    NoRoom,
}

struct Stub {
    era: Option<u16>,
    timeouts: Option<MempoolTimeoutConfig>,
    elapsed: Option<Duration>,
    verdict: Verdict,
    /// The submissions reported as refused.
    refused: AtomicUsize,
}

impl TxValidator for Stub {
    fn validate_tx(&self, _: u16, _: &[u8]) -> Result<(), TxValidationError> {
        unreachable!("the admission loop judges through judge_for_admission")
    }
    fn ledger_era_id(&self) -> Option<u16> {
        self.era
    }
    fn mempool_timeouts(&self) -> Option<MempoolTimeoutConfig> {
        self.timeouts
    }
    fn submission_refused(&self) {
        self.refused.fetch_add(1, Ordering::Relaxed);
    }
    fn judge_for_admission(&self, _: u16, _: &[u8]) -> TimedJudgement {
        TimedJudgement {
            verdict: match self.verdict {
                Verdict::Valid => Ok(MempoolCharge::default()),
                Verdict::LedgerRejects => Err(AdmissionBlock::Rejected(TxValidationError::Other(
                    "the ledger says no".to_string(),
                ))),
                Verdict::NoRoom => Err(AdmissionBlock::NoRoom),
            },
            timing: self.elapsed.map(|elapsed| JudgementTiming {
                elapsed,
                tx_id: TX_ID,
            }),
            judged_era: None,
        }
    }
    fn admission_turn(&self, _: bool) -> BoxFuture<'_, AdmissionTurn> {
        Box::pin(async { AdmissionTurn::default() })
    }
    fn admission_state(&self) -> BoxFuture<'_, AdmissionState> {
        Box::pin(async { AdmissionState::default() })
    }
    fn room_version(&self) -> u64 {
        0
    }
    fn room_size(&self) -> (usize, usize) {
        (0, 0)
    }
    fn room_changed(&self, _: u64) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

/// What the submitter and the pool see of one submission.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// Admitted; the validation time the pool was charged.
    Admitted(Duration),
    /// A rejection the submitter is told (`MempoolTxRejected`): its text, when it is the
    /// mempool's own `ConwayMempoolFailure`.
    Rejected(String),
    /// `ExnMempoolTimeout`: the submitter's connection ends.
    Timeout(Duration),
}

async fn submit(stub: &Stub, remote: bool) -> Outcome {
    submit_tagged(stub, remote, CONWAY).await
}

/// A tx tagged for `tx_era` (the era of its envelope), whatever the ledger's era.
async fn submit_tagged(stub: &Stub, remote: bool, tx_era: u16) -> Outcome {
    let charged = RefCell::new(None);
    let verdict = admit_when_room("test", stub, remote, tx_era, b"tx", |charge, _| {
        *charged.borrow_mut() = Some(charge.validation_time);
        Ok(())
    })
    .await;
    match verdict {
        Ok(Ok(())) => Outcome::Admitted(charged.into_inner().expect("the insert ran")),
        Ok(Err(AdmitError::TimedOut { elapsed })) => Outcome::Timeout(elapsed),
        Ok(Err(other)) => panic!("unexpected admit error {other}"),
        Err(TxValidationError::ConwayMempoolFailure { text }) => Outcome::Rejected(text),
        Err(other) => Outcome::Rejected(format!("{other:?}")),
    }
}

/// The rejection's text for a Conway tx, written out by hand from the Haskell `Show` instances
/// (`HardForkGenTxId` and `NS`, `WrapGenTxId`, `GenTxId`, `TxId`, `SafeHash`), with the
/// duration's `show` put in place of `<DUR>`. Deliberately NOT built the way the code builds it.
fn too_slow(elapsed: &str) -> Outcome {
    const TEXT: &str = "MempoolTxTooSlow (<DUR>) HardForkGenTxId {getHardForkGenTxId = S (S (S (S (S (S (Z (WrapGenTxId {unwrapGenTxId = txid: TxId {unTxId = SafeHash \"abababababababababababababababababababababababababababababababab\"}})))))))}";
    Outcome::Rejected(TEXT.replace("<DUR>", elapsed))
}

fn stub(era: u16, elapsed: Duration, verdict: Verdict) -> Stub {
    Stub {
        era: Some(era),
        timeouts: Some(defaults()),
        elapsed: Some(elapsed),
        verdict,
        refused: AtomicUsize::new(0),
    }
}

/// Within the soft timeout, `dur <= soft` (the bound itself included): admitted, and the pool is
/// told how long it took (`mkResult (FiniteDiffTimeMeasure dur)`, L304).
#[tokio::test]
async fn a_validation_within_the_soft_timeout_is_admitted_with_its_duration() {
    for remote in [true, false] {
        for era in [CONWAY, BABBAGE] {
            for took in [ms(0), ms(500), ms(1000)] {
                assert_eq!(
                    submit(&stub(era, took, Verdict::Valid), remote).await,
                    Outcome::Admitted(took),
                    "remote={remote} era={era} took={took:?}"
                );
            }
        }
    }
}

/// Between soft and hard, `soft < dur <= hard`: Conway, and Dijkstra after it, discards the tx with
/// `ConwayMempoolFailure "MempoolTxTooSlow (dur) txid"`, whoever submitted it, and the
/// submitter stays connected (it gets a rejection, not an exception). Before Conway there is no
/// such error to give (`mkEraMkMempoolApplyTxError` is `Nothing`, `Shelley/Eras.hs` L184-212),
/// so the tx is admitted as it concluded.
#[tokio::test]
async fn a_validation_between_soft_and_hard_is_discarded_from_conway_on() {
    for remote in [true, false] {
        for (took, shown) in [(ms(1001), "1.001s"), (ms(1200), "1.2s"), (ms(1500), "1.5s")] {
            for era in [CONWAY, DIJKSTRA] {
                assert_eq!(
                    submit(&stub(era, took, Verdict::Valid), remote).await,
                    too_slow(shown),
                    "era={era} remote={remote} took={took:?}"
                );
            }
            assert_eq!(
                submit(&stub(BABBAGE, took, Verdict::Valid), remote).await,
                Outcome::Admitted(took),
                "babbage remote={remote} took={took:?}"
            );
        }
    }
}

/// Beyond hard, `dur > hard`: a REMOTE peer's submitter gets the exception (its connection
/// ends), in every era. A LOCAL client on Conway or Dijkstra gets the same soft-style rejection
/// (`(Intervene, Just txerr) -> rejectBecauseOfTimeoutSoft`, L287-288); a local client before
/// Conway gets the exception.
#[tokio::test]
async fn a_validation_beyond_the_hard_timeout_ends_the_remote_connection_and_rejects_the_local_one()
{
    for took in [ms(1501), ms(1600), ms(60_000)] {
        for era in [DIJKSTRA, CONWAY, BABBAGE] {
            assert_eq!(
                submit(&stub(era, took, Verdict::Valid), true).await,
                Outcome::Timeout(took),
                "remote era={era} took={took:?}"
            );
        }
        assert_eq!(
            submit(&stub(BABBAGE, took, Verdict::Valid), false).await,
            Outcome::Timeout(took),
            "local babbage took={took:?}"
        );
    }
    for era in [CONWAY, DIJKSTRA] {
        assert_eq!(
            submit(&stub(era, ms(1600), Verdict::Valid), false).await,
            too_slow("1.6s"),
            "local era={era}"
        );
    }
}

/// The soft check precedes the other outcomes (L294-297 is tried before `NotEnoughSpaceLeft`
/// and `NotProcessed`): a tx that took too long is discarded for that, whatever the validation
/// concluded, and a hard timeout is a timeout whatever it was about to conclude.
#[tokio::test]
async fn the_duration_decides_before_the_verdict_does() {
    // Slow and refused by the ledger: the timeout's rejection, not the ledger's.
    assert_eq!(
        submit(&stub(CONWAY, ms(1200), Verdict::LedgerRejects), true).await,
        too_slow("1.2s")
    );
    // Slow and without room: discarded, not parked.
    assert_eq!(
        submit(&stub(CONWAY, ms(1200), Verdict::NoRoom), true).await,
        too_slow("1.2s")
    );
    assert_eq!(
        submit(&stub(CONWAY, ms(2000), Verdict::NoRoom), true).await,
        Outcome::Timeout(ms(2000))
    );
    // In time: the ledger's own verdict stands.
    assert_eq!(
        submit(&stub(CONWAY, ms(300), Verdict::LedgerRejects), true).await,
        Outcome::Rejected("Other(\"the ledger says no\")".to_string())
    );
    // Before Conway a slow ledger rejection is still the ledger's.
    assert_eq!(
        submit(&stub(BABBAGE, ms(1200), Verdict::LedgerRejects), true).await,
        Outcome::Rejected("Other(\"the ledger says no\")".to_string())
    );
}

/// No timeouts (Haskell's `mbToCfg = Nothing`), or a validator that does not time its
/// judgement: nothing is discarded, however long the tx took.
#[tokio::test]
async fn without_timeouts_or_a_timing_nothing_is_discarded() {
    let mut s = stub(CONWAY, Duration::from_secs(3600), Verdict::Valid);
    s.timeouts = None;
    assert_eq!(submit(&s, true).await, Outcome::Admitted(Duration::ZERO));
    let mut s = stub(CONWAY, Duration::from_secs(3600), Verdict::Valid);
    s.elapsed = None;
    assert_eq!(submit(&s, true).await, Outcome::Admitted(Duration::ZERO));
}

/// A ledger the validator does not know the era of cannot phrase the mempool's own error.
#[tokio::test]
async fn an_unknown_ledger_era_has_no_soft_rejection() {
    let mut s = stub(CONWAY, ms(1200), Verdict::Valid);
    s.era = None;
    assert_eq!(submit(&s, true).await, Outcome::Admitted(ms(1200)));
    assert_eq!(submit(&s, false).await, Outcome::Admitted(ms(1200)));
}

/// The configured values are what the comparison uses, not the defaults.
#[tokio::test]
async fn the_configured_timeouts_are_the_ones_applied() {
    let mut s = stub(CONWAY, ms(300), Verdict::Valid);
    s.timeouts = Some(MempoolTimeoutConfig {
        soft: ms(100).into(),
        hard: ms(200).into(),
        capacity: ms(5000).into(),
    });
    assert_eq!(submit(&s, true).await, Outcome::Timeout(ms(300)));
    s.elapsed = Some(ms(150));
    assert_eq!(submit(&s, true).await, too_slow("0.15s"));
    s.elapsed = Some(ms(100));
    assert_eq!(submit(&s, true).await, Outcome::Admitted(ms(100)));
}

/// `show` of a `DiffTime`: seconds as a fixed-point number with no trailing zeros and no
/// trailing point, then `s`.
#[test]
fn a_duration_is_shown_as_a_haskell_difftime() {
    for (d, shown) in [
        (Duration::from_secs(2), "2s"),
        (ms(1500), "1.5s"),
        (ms(1), "0.001s"),
        (Duration::from_nanos(1), "0.000000001s"),
        (Duration::from_nanos(1_234_567_890), "1.23456789s"),
        (Duration::ZERO, "0s"),
    ] {
        assert_eq!(crate::haskell_diff_time(d), shown);
    }
}

/// The text, whole, for the txs of three different eras: the number of `S` is the tx's own era
/// index, the record wrapper and the closing brace are always there. Hand-written literals.
#[tokio::test]
async fn the_rejection_text_is_haskells_show_of_the_hard_fork_tx_id() {
    let s = stub(CONWAY, ms(1200), Verdict::Valid);
    assert_eq!(
        submit_tagged(&s, false, 6).await,
        Outcome::Rejected(
            "MempoolTxTooSlow (1.2s) HardForkGenTxId {getHardForkGenTxId = S (S (S (S (S (S (Z (WrapGenTxId {unwrapGenTxId = txid: TxId {unTxId = SafeHash \"abababababababababababababababababababababababababababababababab\"}})))))))}"
                .to_string()
        )
    );
    // A Babbage-tagged tx in a Conway ledger: five `S`.
    assert_eq!(
        submit_tagged(&s, false, 5).await,
        Outcome::Rejected(
            "MempoolTxTooSlow (1.2s) HardForkGenTxId {getHardForkGenTxId = S (S (S (S (S (Z (WrapGenTxId {unwrapGenTxId = txid: TxId {unTxId = SafeHash \"abababababababababababababababababababababababababababababababab\"}}))))))}"
                .to_string()
        )
    );
    // The first Shelley-based era: one `S`. Byron's own ids show differently (`Condense`),
    // but only a Conway ledger phrases this text, and it refuses a Byron tx before it is timed.
    assert_eq!(
        submit_tagged(&s, false, 1).await,
        Outcome::Rejected(
            "MempoolTxTooSlow (1.2s) HardForkGenTxId {getHardForkGenTxId = S (Z (WrapGenTxId {unwrapGenTxId = txid: TxId {unTxId = SafeHash \"abababababababababababababababababababababababababababababababab\"}}))}"
                .to_string()
        )
    );
}

fn with_timeouts(soft: i128, hard: i128) -> Stub {
    let mut s = stub(CONWAY, Duration::ZERO, Verdict::Valid);
    s.timeouts = Some(MempoolTimeoutConfig {
        soft: dugite_primitives::mempool::DiffTime::from_nanos(soft),
        hard: dugite_primitives::mempool::DiffTime::from_nanos(hard),
        capacity: ms(5000).into(),
    });
    s
}

/// cardano-node accepts any `DiffTime` (`POM.hs` L939-947 checks only all-or-none), and the
/// mempool then does what `dur > soft` and `timeout hard` do with it. A NEGATIVE hard timeout is
/// no timeout (`System.Timeout.timeout` runs the action): the soft check alone decides.
#[tokio::test]
async fn a_negative_hard_timeout_never_fires() {
    let mut s = with_timeouts(1_000_000_000, -1);
    s.elapsed = Some(Duration::from_secs(3600));
    // Remote, Conway: the soft rejection, never the exception.
    assert_eq!(submit(&s, true).await, too_slow("3600s"));
    assert_eq!(submit(&s, false).await, too_slow("3600s"));
    // Before Conway nothing can phrase it: admitted.
    s.era = Some(BABBAGE);
    assert_eq!(
        submit(&s, true).await,
        Outcome::Admitted(Duration::from_secs(3600))
    );
}

/// A ZERO hard timeout is `timeout 0`, which returns `Nothing` without running the action: every
/// tx takes the hard path, whatever it took. A hard timeout below one microsecond is zero
/// (`diffTimeToMicrosecondsAsInt` rounds down); one microsecond is a real timeout.
#[tokio::test]
async fn a_zero_hard_timeout_always_fires() {
    for hard in [0, 999] {
        let mut s = with_timeouts(1_000_000_000, hard);
        s.elapsed = Some(Duration::ZERO);
        assert_eq!(submit(&s, true).await, Outcome::Timeout(Duration::ZERO));
        assert_eq!(submit(&s, false).await, too_slow("0s"));
        s.era = Some(BABBAGE);
        assert_eq!(submit(&s, false).await, Outcome::Timeout(Duration::ZERO));
    }
    let mut s = with_timeouts(1_000_000_000, 1_000);
    s.elapsed = Some(Duration::from_nanos(1_000));
    assert_eq!(
        submit(&s, true).await,
        Outcome::Admitted(Duration::from_nanos(1_000))
    );
    s.elapsed = Some(Duration::from_nanos(1_001));
    assert_eq!(
        submit(&s, true).await,
        Outcome::Timeout(Duration::from_nanos(1_001))
    );
}

/// `dur > soft` with a NEGATIVE soft timeout is true of every duration, zero included; with a
/// ZERO one it is true of every duration but zero.
#[tokio::test]
async fn a_negative_or_zero_soft_timeout_compares_as_haskell_compares() {
    let mut s = with_timeouts(-1, 1_500_000_000);
    s.elapsed = Some(Duration::ZERO);
    assert_eq!(submit(&s, true).await, too_slow("0s"));
    let mut s = with_timeouts(0, 1_500_000_000);
    s.elapsed = Some(Duration::ZERO);
    assert_eq!(submit(&s, true).await, Outcome::Admitted(Duration::ZERO));
    s.elapsed = Some(Duration::from_nanos(1));
    assert_eq!(submit(&s, true).await, too_slow("0.000000001s"));
}

/// One report for each submission that ends without the tx admitted, none for one that is.
#[tokio::test]
async fn a_refused_submission_is_reported_once() {
    let submitted = |elapsed, verdict| async move {
        let s = stub(CONWAY, elapsed, verdict);
        submit(&s, true).await;
        s.refused.into_inner()
    };
    assert_eq!(submitted(ms(10), Verdict::Valid).await, 0);
    assert_eq!(submitted(ms(10), Verdict::LedgerRejects).await, 1);
    assert_eq!(submitted(ms(1_200), Verdict::Valid).await, 1, "too slow");
    assert_eq!(submitted(ms(1_600), Verdict::Valid).await, 1, "timed out");

    // An insert the pool refuses for another reason is not tried again, and is reported.
    let s = stub(CONWAY, ms(10), Verdict::Valid);
    let mut inserts = 0;
    let outcome = admit_when_room("test", &s, true, CONWAY, b"tx", |_, _| {
        inserts += 1;
        Err::<(), _>(AdmitError::Other(Box::new(TxValidationError::Other(
            "the pool".to_string(),
        ))))
    })
    .await;
    assert!(matches!(outcome, Ok(Err(AdmitError::Other(_)))));
    assert_eq!((inserts, s.refused.into_inner()), (1, 1));
}

/// A tx whose basis moved before its insert is judged again, however often that happens, and
/// admitted when it stops: never refused for it, and so never reported as refused. Haskell's
/// `doAddTx` has no such refusal (ouroboros-consensus 5.5.0.0 `Mempool/Update.hs` L207-317).
#[tokio::test]
async fn a_tx_whose_basis_moved_is_judged_again_however_often_and_never_refused_for_it() {
    for moves in [
        0usize,
        1,
        crate::MAX_STALE_BASIS_RETRIES,
        crate::MAX_STALE_BASIS_RETRIES + 1,
        4 * crate::MAX_STALE_BASIS_RETRIES + 9,
    ] {
        let s = stub(CONWAY, ms(10), Verdict::Valid);
        let mut inserts = 0usize;
        let outcome = admit_when_room("test", &s, true, CONWAY, b"tx", |_, _| {
            inserts += 1;
            if inserts <= moves {
                Err(AdmitError::StaleBasis)
            } else {
                Ok(inserts)
            }
        })
        .await;
        assert!(
            matches!(outcome, Ok(Ok(n)) if n == moves + 1),
            "{moves} moves: {outcome:?}"
        );
        assert_eq!(s.refused.into_inner(), 0, "{moves} moves: not a refusal");
    }
}

/// The verdict of the last judgement is the one that counts: a tx the pool refuses once the
/// basis has settled is refused with that reason, not with a word about the basis.
#[tokio::test]
async fn a_tx_judged_again_gets_the_verdict_of_its_last_judgement() {
    let s = stub(CONWAY, ms(10), Verdict::Valid);
    let mut inserts = 0usize;
    let outcome = admit_when_room("test", &s, true, CONWAY, b"tx", |_, _| {
        inserts += 1;
        if inserts <= crate::MAX_STALE_BASIS_RETRIES + 3 {
            Err::<(), _>(AdmitError::StaleBasis)
        } else {
            Err(AdmitError::Other(Box::new(TxValidationError::Other(
                "the pool".to_string(),
            ))))
        }
    })
    .await;
    assert!(
        matches!(outcome, Ok(Err(AdmitError::Other(_)))),
        "{outcome:?}"
    );
    assert_eq!(inserts, crate::MAX_STALE_BASIS_RETRIES + 4);
}
