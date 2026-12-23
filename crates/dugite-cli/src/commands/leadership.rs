//! `query leadership-schedule`: what cardano-api 11.12.0.0 `Cardano/Api/LedgerState.hs`
//! computes before it runs the leader check over the epoch's slots
//! (`currentEpochEligibleLeadershipSlots` L2169-2219, `nextEpochEligibleLeadershipSlots`
//! L1990-2103), and how cardano-cli 11.7.0.0 prints the result (`EraBased/Query/Run.hs`
//! L1509-1583).
//!
//! The checks are made in cardano-api's order, so the same state gives the same refusal.

use anyhow::{bail, Result};
use dugite_primitives::hash::{blake2b_256, Hash32};

use super::query::{
    ratio_to_f64, slot_to_utc, summary_for_slot, EraSummaryView, Nonce, PraosNonces,
};

/// Conway. cardano-cli's `supportedEra` (`Query/Run.hs` L2115-2121) knows Conway and Dijkstra
/// only, so no TPraos era, extra entropy or overlay schedule can reach the calculation.
pub(super) const FIRST_SUPPORTED_ERA: u32 = 6;

/// `stabilityWindowConst`, `inEonForShelleyBasedEra @ConwayEraOnwards 3 (const 4)`.
const STABILITY_WINDOW_CONST: u128 = 4;

/// The leader check's inputs for one epoch.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ScheduleInputs {
    pub(super) first_slot: u64,
    /// Inclusive.
    pub(super) last_slot: u64,
    pub(super) nonce: Hash32,
    /// The pool's stake over the total active stake.
    pub(super) sigma: (u64, u64),
}

/// `epochInfoRange`: the first and last slot of `epoch`, from the node's era history. An epoch
/// that starts at or after the history's end is past the horizon.
fn epoch_range(history: &[EraSummaryView], epoch: u64) -> Result<(u64, u64)> {
    history
        .iter()
        .find_map(|era| {
            let epochs = epoch.checked_sub(era.start_epoch)?;
            let first = era
                .start_slot
                .checked_add(epochs.checked_mul(era.epoch_size)?)?;
            let last = first.checked_add(era.epoch_size.checked_sub(1)?)?;
            era.end_slot
                .is_none_or(|end| first < end)
                .then_some((first, last))
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Error while calculating the slot range: Past horizon: epoch {epoch} is past the \
                 end of the node's era history"
            )
        })
}

/// `floor (fromRational @Double (4 * k / f))`.
fn stability_window(security_param: u64, (f_num, f_den): (u64, u64)) -> Result<u64> {
    let out_of_range =
        || anyhow::anyhow!("the genesis security parameter over activeSlotsCoeff is out of range");
    let num = (STABILITY_WINDOW_CONST * u128::from(security_param))
        .checked_mul(u128::from(f_den))
        .ok_or_else(out_of_range)?;
    let (mut a, mut b) = (num, u128::from(f_num));
    while b != 0 {
        (a, b) = (b, a % b);
    }
    match (u64::try_from(num / a), u128::from(f_num) / a) {
        (Ok(num), den) => Ok(ratio_to_f64(num, den as u64).floor() as u64),
        _ => Err(out_of_range()),
    }
}

/// `(⭒)` (cardano-ledger 8af7a3a915a2 `BaseTypes.hs`): `NeutralNonce` is the identity.
fn combine(a: Nonce, b: Nonce) -> Nonce {
    match (a, b) {
        (Some(a), Some(b)) => Some(*blake2b_256(&[a, b].concat()).as_bytes()),
        (a, b) => a.or(b),
    }
}

/// The nonce of the leader check. `NeutralNonce` has its own VRF input (`mkInputVRF` hashes the
/// slot alone), but no Praos chain can hold it: the first epoch nonce is the genesis hash.
fn leader_nonce(nonce: Nonce) -> Result<Hash32> {
    match nonce {
        Some(bytes) => Ok(Hash32::from_bytes(bytes)),
        None => bail!("The node has no epoch nonce"),
    }
}

/// `LeaderErrStakePoolHasNoStake`.
fn has_no_stake(pool_id: &[u8; 28]) -> anyhow::Error {
    anyhow::anyhow!("The stake pool: \"{}\" has no stake", hex::encode(pool_id))
}

/// `sigma` is the pool's `individualPoolStake` in the `set` snapshot's distribution, `None` if
/// the pool is not in it.
pub(super) fn current_epoch(
    history: &[EraSummaryView],
    epoch: u64,
    nonces: &PraosNonces,
    pool_id: &[u8; 28],
    sigma: Option<(u64, u64)>,
) -> Result<ScheduleInputs> {
    let (first_slot, last_slot) = epoch_range(history, epoch)?;
    Ok(ScheduleInputs {
        first_slot,
        last_slot,
        nonce: leader_nonce(nonces.epoch)?,
        sigma: sigma.ok_or_else(|| has_no_stake(pool_id))?,
    })
}

/// The schedule of the epoch after `epoch`. `tip` is `None` at genesis. `mark` is the pool's
/// stake and the total active stake in the `mark` snapshot.
///
/// `GetStakeSnapshots` reports 0 both for a pool that is not in the snapshot's distribution and
/// for one whose delegators hold nothing. cardano-cli refuses the first and prints an empty
/// schedule for the second; both are refused here. Neither pool leads any slot.
#[allow(clippy::too_many_arguments)]
pub(super) fn next_epoch(
    history: &[EraSummaryView],
    epoch: u64,
    tip: Option<u64>,
    security_param: u64,
    active_slots_coeff: (u64, u64),
    nonces: &PraosNonces,
    pool_id: &[u8; 28],
    mark: Option<(u64, u64)>,
) -> Result<ScheduleInputs> {
    let (_, current_last_slot) = epoch_range(history, epoch)?;
    let (first_slot, last_slot) = epoch_range(history, epoch + 1)?;

    let window = stability_window(security_param, active_slots_coeff)?;
    // `SlotNo` subtraction wraps: a window longer than the chain so far is never stable.
    let stable_after = current_last_slot.wrapping_sub(window);
    match tip {
        None => bail!("Leadership schedule currently cannot be calculated from genesis"),
        Some(tip) if tip <= stable_after => bail!(
            "The current stake distribution is currently unstable and therefore we cannot \
             predict the following epoch's leadership schedule. Please wait until : SlotNo \
             {stable_after} before running the leadership-schedule command again. \n\
             Current slot: SlotNo {tip} \n\
             Stability window: SlotNo {window} \n\
             Calculated last slot of current epoch: SlotNo {current_last_slot}"
        ),
        Some(_) => {}
    }

    if nonces.evolving == nonces.candidate {
        bail!("Candidate nonce is still evolving");
    }
    Ok(ScheduleInputs {
        first_slot,
        last_slot,
        nonce: leader_nonce(combine(nonces.candidate, nonces.previous_lab))?,
        sigma: mark
            .filter(|(stake, _)| *stake > 0)
            .ok_or_else(|| has_no_stake(pool_id))?,
    })
}

/// `epochInfoSlotToUTCTime`: each era has its own slot length, so the time comes from the era
/// history too. ISO 8601, as aeson writes a `UTCTime`.
fn slot_time(history: &[EraSummaryView], system_start_unix: u64, slot: u64) -> Result<String> {
    let era = summary_for_slot(history, slot)
        .ok_or_else(|| anyhow::anyhow!("Past horizon: slot {slot}"))?;
    let micros = era.start_time_pico / 1_000_000
        + u128::from(slot - era.start_slot) * u128::from(era.slot_length_ms) * 1_000;
    Ok(slot_to_utc(u64::try_from(micros)?, system_start_unix, 1))
}

/// `Json.encodeJson . leadershipScheduleToJson`: aeson-pretty, 4 spaces, no final newline.
pub(super) fn render_json(
    slots: &[u64],
    history: &[EraSummaryView],
    system_start_unix: u64,
) -> Result<String> {
    if slots.is_empty() {
        return Ok("[]".to_string());
    }
    let entries = slots
        .iter()
        .map(|slot| {
            let time = slot_time(history, system_start_unix, *slot)?;
            Ok(format!(
                "    {{\n        \"slotNumber\": {slot},\n        \"slotTime\": \"{time}\"\n    }}"
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(format!("[\n{}\n]", entries.join(",\n")))
}

/// The JSON value through `Data.Yaml`.
pub(super) fn render_yaml(
    slots: &[u64],
    history: &[EraSummaryView],
    system_start_unix: u64,
) -> Result<String> {
    if slots.is_empty() {
        return Ok("[]\n".to_string());
    }
    slots
        .iter()
        .map(|slot| {
            let time = slot_time(history, system_start_unix, *slot)?;
            Ok(format!("- slotNumber: {slot}\n  slotTime: {time}\n"))
        })
        .collect()
}

/// `leadershipScheduleToText`: a time is `show UTCTime`, `2022-10-25 00:00:00 UTC`.
pub(super) fn render_text(
    slots: &[u64],
    history: &[EraSummaryView],
    system_start_unix: u64,
) -> Result<String> {
    const TITLE: &str = "     SlotNo                          UTC Time              ";
    let mut out = format!("{TITLE}\n{}\n", "-".repeat(TITLE.len() + 2));
    for slot in slots {
        let time = slot_time(history, system_start_unix, *slot)?
            .replace('T', " ")
            .replace('Z', " UTC");
        out.push_str(&format!("     {slot}                   {time}\n"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const POOL: [u8; 28] = [0x11; 28];
    const MAINNET_START: u64 = 1_506_203_091; // 2017-09-23T21:44:51Z
    const F: (u64, u64) = (1, 20);

    /// 21,600-slot Byron epochs of 20 s slots, then 432,000-slot epochs of 1 s slots.
    fn history(byron_epochs: u64, end_slot: Option<u64>) -> Vec<EraSummaryView> {
        let byron_slots = byron_epochs * 21_600;
        vec![
            EraSummaryView {
                start_time_pico: 0,
                start_slot: 0,
                start_epoch: 0,
                end_slot: Some(byron_slots),
                epoch_size: 21_600,
                slot_length_ms: 20_000,
            },
            EraSummaryView {
                start_time_pico: u128::from(byron_slots) * 20 * 1_000_000_000_000,
                start_slot: byron_slots,
                start_epoch: byron_epochs,
                end_slot,
                epoch_size: 432_000,
                slot_length_ms: 1_000,
            },
        ]
    }

    /// preprod: 4 Byron epochs. The history ends with epoch 200, as it does late in epoch 199.
    const PREPROD_200_END: u64 = 84_758_400 + 432_000;

    fn bytes(hex: &str) -> [u8; 32] {
        hex::decode(hex).unwrap().try_into().unwrap()
    }

    fn nonces() -> PraosNonces {
        PraosNonces {
            evolving: Some([1; 32]),
            candidate: Some([2; 32]),
            epoch: Some([3; 32]),
            previous_lab: Some([6; 32]),
        }
    }

    /// `--next` in preprod's epoch 199 (last slot 84,758,399; stable from 84,585,600).
    fn next_in_199(
        end_slot: u64,
        tip: Option<u64>,
        nonces: &PraosNonces,
        mark: Option<(u64, u64)>,
    ) -> Result<ScheduleInputs> {
        let history = history(4, Some(end_slot));
        next_epoch(&history, 199, tip, 2_160, F, nonces, &POOL, mark)
    }

    /// The bounds of real epochs: the first slots are the ones the preprod and mainnet chains
    /// have, which `epoch * epoch_length` and `slot % epoch_length` both miss.
    #[test]
    fn epoch_range_counts_from_the_era_start() {
        let preprod = history(4, Some(PREPROD_200_END));
        assert_eq!(epoch_range(&preprod, 0).unwrap(), (0, 21_599));
        assert_eq!(epoch_range(&preprod, 3).unwrap(), (64_800, 86_399));
        assert_eq!(epoch_range(&preprod, 4).unwrap(), (86_400, 518_399));
        assert_eq!(
            epoch_range(&preprod, 200).unwrap(),
            (84_758_400, 85_190_399)
        );
        let err = epoch_range(&preprod, 201).unwrap_err().to_string();
        assert!(err.contains("Past horizon: epoch 201"), "{err}");

        let mainnet = history(208, None);
        assert_eq!(epoch_range(&mainnet, 208).unwrap(), (4_492_800, 4_924_799));
        assert_eq!(
            epoch_range(&mainnet, 500).unwrap(),
            (130_636_800, 131_068_799)
        );
    }

    /// preprod's epoch 199 to 200. The nonces were rolled over the chain's own headers from the
    /// Shelley genesis hash; the VRF proof is the one in the header of epoch 200's first block,
    /// slot 84,758,408, all read from the ImmutableDB of a preprod node. It verifies under `candidate ⭒ previousLabNonce` and not under the
    /// candidate alone.
    #[test]
    fn the_next_nonce_is_the_one_a_real_preprod_header_uses() {
        let candidate = bytes("a3e39be78820443b7b5e6a5484c940a749075b3fe03d82a9c65ec29681fecb03");
        let state = PraosNonces {
            candidate: Some(candidate),
            previous_lab: Some(bytes(
                "a2ece5a6b72ce5a198d4610877c0abc01ecf8fc47a31733b5579cadfae11c987",
            )),
            ..nonces()
        };
        let got = next_in_199(PREPROD_200_END, Some(84_758_387), &state, Some((1, 3))).unwrap();
        assert_eq!((got.first_slot, got.last_slot), (84_758_400, 85_190_399));
        assert_eq!(got.sigma, (1, 3));

        let verifies = |nonce: &[u8]| {
            let alpha = blake2b_256(&[&84_758_408u64.to_be_bytes()[..], nonce].concat());
            dugite_crypto::vrf::verify_vrf_proof(
                &bytes("b50da8227c095a612840822b985b7b73966bb8b3dd57a9439c83e7ff3c8991c0"),
                &hex::decode(
                    "0fec0d805d54adb7dd216a47fee5821775b3e1c0bac7709ebc670cba4b51422d\
                     dd09f3c22c9df4c1db2c23face7eaaf0de29cc83ae67a629463abdb6d6032759\
                     db7ff41af84eec6bfe8d33ca2a83dc0e",
                )
                .unwrap(),
                alpha.as_bytes(),
            )
            .is_ok()
        };
        assert!(verifies(got.nonce.as_bytes()));
        assert!(!verifies(&candidate));
    }

    #[test]
    fn neutral_nonce_is_the_identity() {
        let a = Some([7; 32]);
        assert_eq!(combine(a, None), a);
        assert_eq!(combine(None, a), a);
        assert_eq!(combine(None, None), None);
        assert_ne!(combine(a, Some([0; 32])), a);
        assert!(leader_nonce(None).is_err());
    }

    /// Each refusal with its cardano-api text, in cardano-api's order: a state with several
    /// faults reports the first.
    #[test]
    fn next_epoch_refuses_in_cardano_api_order() {
        let still = PraosNonces {
            candidate: Some([1; 32]),
            ..nonces()
        };
        let refusal = |end, tip, nonces: &PraosNonces| {
            next_in_199(end, tip, nonces, None).unwrap_err().to_string()
        };
        // The history ends with epoch 199.
        let err = refusal(84_758_400, None, &still);
        assert!(
            err.starts_with("Error while calculating the slot range: "),
            "{err}"
        );
        assert_eq!(
            refusal(PREPROD_200_END, None, &still),
            "Leadership schedule currently cannot be calculated from genesis"
        );
        // 84,758,399 - 4 * 2,160 * 20 is the last slot that is too early.
        assert_eq!(
            refusal(PREPROD_200_END, Some(84_585_599), &still),
            "The current stake distribution is currently unstable and therefore we cannot \
             predict the following epoch's leadership schedule. Please wait until : SlotNo \
             84585599 before running the leadership-schedule command again. \n\
             Current slot: SlotNo 84585599 \n\
             Stability window: SlotNo 172800 \n\
             Calculated last slot of current epoch: SlotNo 84758399"
        );
        assert_eq!(
            refusal(PREPROD_200_END, Some(84_585_600), &still),
            "Candidate nonce is still evolving"
        );
        let no_stake = format!("The stake pool: \"{}\" has no stake", "11".repeat(28));
        assert_eq!(
            refusal(PREPROD_200_END, Some(84_585_600), &nonces()),
            no_stake
        );
        let zero = next_in_199(PREPROD_200_END, Some(84_585_600), &nonces(), Some((0, 9)));
        assert_eq!(zero.unwrap_err().to_string(), no_stake);
        assert_eq!(
            current_epoch(&history(4, None), 199, &nonces(), &POOL, None)
                .unwrap_err()
                .to_string(),
            no_stake
        );
    }

    /// `Word64` subtraction wraps: a window longer than the chain leaves no stable slot.
    #[test]
    fn a_window_longer_than_the_chain_is_never_stable() {
        let history = history(0, None);
        let err = next_epoch(
            &history[1..],
            0,
            Some(431_998),
            5_400,
            F,
            &nonces(),
            &POOL,
            Some((1, 1)),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("until : SlotNo 18446744073709551615 "),
            "{err}"
        );
    }

    #[test]
    fn stability_window_is_the_floor_of_4k_over_f() {
        assert_eq!(stability_window(2_160, F).unwrap(), 172_800);
        assert_eq!(stability_window(40, (1, 2)).unwrap(), 320);
        assert_eq!(stability_window(10, (3, 10)).unwrap(), 133);
        assert!(stability_window(u64::MAX, (1, u64::MAX)).is_err());
    }

    /// Mainnet: Byron slots last 20 s, so a time counted in 1 s slots from the system start
    /// is years early.
    #[test]
    fn slot_times_come_from_the_slots_own_era() {
        let mainnet = history(208, None);
        let time = |slot| slot_time(&mainnet, MAINNET_START, slot).unwrap();
        assert_eq!(time(1), "2017-09-23T21:45:11Z");
        assert_eq!(time(4_492_800), "2020-07-29T21:44:51Z");
        assert_eq!(time(4_924_800), "2020-08-03T21:44:51Z");

        // Real blocks and their `block_time` as Koios (cardano-db-sync) reports them:
        // mainnet block 3,000,000 (Byron) and 14,363,178, preprod block 3,000,000. From
        // api.koios.rest and preprod.koios.rest, `/api/v1/blocks?block_height=eq.<n>`, on
        // 2026-12-23: 1566233751, 1797961852 and 1734535125.
        assert_eq!(time(3_001_533), "2019-08-19T16:55:51Z");
        assert_eq!(time(206_395_561), "2026-12-22T17:50:52Z");
        let preprod = history(4, None);
        const PREPROD_START: u64 = 1_654_041_600;
        assert_eq!(
            slot_time(&preprod, PREPROD_START, 78_851_925).unwrap(),
            "2024-12-18T15:18:45Z"
        );

        let fast = [EraSummaryView {
            start_time_pico: 0,
            start_slot: 0,
            start_epoch: 0,
            end_slot: Some(10),
            epoch_size: 500,
            slot_length_ms: 200,
        }];
        assert_eq!(
            slot_time(&fast, 1_666_656_000, 7).unwrap(),
            "2022-10-25T00:00:01.4Z"
        );
        assert!(slot_time(&fast, 1_666_656_000, 10).is_err());
    }
}
