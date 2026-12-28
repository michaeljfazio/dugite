//! `nesRu`, the reward update of the running epoch (`NewEpochState[4]`).

use super::cbor_utils::{
    decode_array_len, decode_credential, decode_hash28, decode_int, decode_rational, decode_seq,
    decode_uint, skip_cbor_value, MapReader,
};
use super::types::{HaskellReward, HaskellRewardUpdate};
use super::{decode_likelihoods, decode_nonmyopic};
use crate::error::SerializationError;

/// Read an array header and require `expected` elements.
fn expect_array(data: &[u8], what: &str, expected: usize) -> Result<usize, SerializationError> {
    let (len, n) = decode_array_len(data)?;
    if len != expected {
        return Err(SerializationError::CborDecode(format!(
            "{what}: expected array({expected}), got array({len})"
        )));
    }
    Ok(n)
}

/// Decode `StrictMaybe PulsingRewUpdate`.
///
/// ```haskell
/// -- cardano-ledger 8af7a3a915, Shelley/RewardUpdate.hs
/// encCBOR (Pulsing s p) = encode (Sum Pulsing 0 !> To s !> To p)
/// encCBOR (Complete r)  = encode (Sum Complete 1 !> To r)
/// ```
///
/// Only what the rest of the state does not give, or can be compared with, is returned. The
/// other parts are skipped: the rewards done so far, those of the leaders, and the pools.
pub(super) fn decode_reward_update(
    data: &[u8],
) -> Result<(Option<HaskellRewardUpdate>, usize), SerializationError> {
    let (len, mut off) = decode_array_len(data)?;
    match len {
        0 => return Ok((None, off)),
        1 => {}
        _ => {
            return Err(SerializationError::CborDecode(format!(
                "nesRu: a StrictMaybe has 0 or 1 elements, got {len}"
            )))
        }
    }
    let (fields, n) = decode_array_len(&data[off..])?;
    off += n;
    let (tag, n) = decode_uint(&data[off..])?;
    off += n;
    let update = match (tag, fields) {
        (0, 3) => {
            let (update, n) = decode_pulsing(&data[off..])?;
            off += n;
            update
        }
        (1, 2) => {
            // RewardUpdate = [deltaT, -deltaR, rs, -deltaF, nonMyopic]
            off += expect_array(&data[off..], "RewardUpdate", 5)?;
            let (delta_treasury, n) = decode_int(&data[off..])?;
            off += n;
            let (delta_reserves, n) = decode_int(&data[off..])?;
            off += n;
            let mut rewards = Vec::new();
            let (mut reader, n) = MapReader::new(&data[off..])?;
            off += n;
            while reader.has_next(&data[off..])? {
                let (credential, n) = decode_credential(&data[off..])?;
                off += n;
                off += set_tag(&data[off..]);
                let (of_pools, n) = decode_seq(&data[off..], decode_reward)?;
                off += n;
                rewards.push((credential, of_pools));
            }
            off += reader.finish(&data[off..])?;
            let (fees, n) = decode_int(&data[off..])?;
            off += n;
            let (non_myopic, n) = decode_nonmyopic(&data[off..])?;
            off += n;
            HaskellRewardUpdate::Complete {
                fees,
                delta_treasury,
                delta_reserves,
                rewards,
                non_myopic,
            }
        }
        _ => {
            return Err(SerializationError::CborDecode(format!(
                "nesRu: tag {tag} with {fields} fields, expected 0 with 3 or 1 with 2"
            )))
        }
    };
    Ok((Some(update), off))
}

/// The length of the optional tag 258 of a set.
fn set_tag(data: &[u8]) -> usize {
    if data.starts_with(&[0xd9, 0x01, 0x02]) {
        3
    } else {
        0
    }
}

/// `Reward = [0 for a member's or 1 for the leader's, pool, amount]`.
fn decode_reward(data: &[u8]) -> Result<(HaskellReward, usize), SerializationError> {
    let mut off = expect_array(data, "Reward", 3)?;
    let (kind, n) = decode_uint(&data[off..])?;
    off += n;
    if kind > 1 {
        return Err(SerializationError::CborDecode(format!(
            "RewardType: expected 0 or 1, got {kind}"
        )));
    }
    let (pool, n) = decode_hash28(&data[off..])?;
    off += n;
    let (amount, n) = decode_int(&data[off..])?;
    off += n;
    Ok(((kind == 0, pool, amount), off))
}

/// `RewardSnapShot` and `RSLP`, the two fields of `Pulsing`.
fn decode_pulsing(data: &[u8]) -> Result<(HaskellRewardUpdate, usize), SerializationError> {
    let mut off = 0;
    // RewardSnapShot = [fees, protVer, nonMyopic, deltaR1, R, deltaT1, likelihoods, leaders]
    off += expect_array(data, "RewardSnapShot", 8)?;
    let (fees, n) = decode_int(&data[off..])?;
    off += n;
    off += skip_cbor_value(&data[off..])?;
    off += skip_cbor_value(&data[off..])?;
    let (delta_r1, n) = decode_int(&data[off..])?;
    off += n;
    off += skip_cbor_value(&data[off..])?;
    let (delta_t1, n) = decode_int(&data[off..])?;
    off += n;
    let (likelihoods, n) = decode_likelihoods(&data[off..])?;
    off += n;
    off += skip_cbor_value(&data[off..])?;

    // RSLP = [pulseSize, FreeVars, balance, RewardAns]
    off += expect_array(&data[off..], "RewardPulser", 4)?;
    let (pulse_size, n) = decode_uint(&data[off..])?;
    off += n;
    // FreeVars = [addrsRew, totalStake, protVer, poolRewardInfo]; cardano-node 12.0.1 has
    // [.., protVer, minPoolCost, minPoolMargin, poolRewardInfo] (`Shelley/RewardUpdate.hs`
    // L224-242).
    let (free_vars, n) = decode_array_len(&data[off..])?;
    off += n;
    if free_vars != 4 && free_vars != 6 {
        return Err(SerializationError::CborDecode(format!(
            "FreeVars: expected array(4|6), got array({free_vars})"
        )));
    }
    off += set_tag(&data[off..]);
    let (accounts, n) = decode_seq(&data[off..], decode_credential)?;
    off += n;
    let (total_stake, n) = decode_int(&data[off..])?;
    off += n;
    off += skip_cbor_value(&data[off..])?;
    let mut min_pool = None;
    if free_vars == 6 {
        let (cost, n) = decode_uint(&data[off..])?;
        off += n;
        let (margin, n) = decode_rational(&data[off..])?;
        off += n;
        min_pool = Some((cost, margin));
    }
    off += skip_cbor_value(&data[off..])?;

    let (mut reader, n) = MapReader::new(&data[off..])?;
    off += n;
    let mut remaining = 0;
    while reader.has_next(&data[off..])? {
        let (_, n) = decode_credential(&data[off..])?;
        off += n;
        off += skip_cbor_value(&data[off..])?;
        remaining += 1;
    }
    off += reader.finish(&data[off..])?;
    off += expect_array(&data[off..], "RewardAns", 2)?;
    off += skip_cbor_value(&data[off..])?;
    off += skip_cbor_value(&data[off..])?;

    Ok((
        HaskellRewardUpdate::Pulsing {
            fees,
            delta_r1,
            delta_t1,
            likelihoods,
            total_stake,
            min_pool,
            accounts,
            pulse_size,
            remaining,
        },
        off,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash28;

    /// `nesRu` as cardano-node 11.0.1 sent it (`tests/fixtures/nesru/README.md`).
    fn captured(hex: &str) -> Vec<u8> {
        let lines = hex.lines().filter(|line| !line.starts_with('#'));
        hex::decode(lines.collect::<String>().trim()).unwrap()
    }
    fn pulsing() -> Vec<u8> {
        captured(include_str!("../../../../tests/fixtures/nesru/pulsing.hex"))
    }
    fn complete() -> Vec<u8> {
        captured(include_str!(
            "../../../../tests/fixtures/nesru/complete-nonzero.hex"
        ))
    }

    /// The expected values were read from the bytes with another decoder.
    #[test]
    fn the_captured_updates_decode_to_their_last_byte() {
        assert_eq!(decode_reward_update(&[0x80]).unwrap(), (None, 1));

        let bytes = pulsing();
        let (update, n) = decode_reward_update(&bytes).unwrap();
        assert_eq!(n, bytes.len());
        let Some(HaskellRewardUpdate::Pulsing {
            fees,
            delta_r1,
            delta_t1,
            likelihoods,
            total_stake,
            min_pool,
            accounts,
            pulse_size,
            remaining,
        }) = update
        else {
            panic!("{update:?}")
        };
        assert_eq!(min_pool, None, "11.0.1 has neither");
        assert_eq!((fees, delta_r1), (0, 17_989_722_017_445));
        assert_eq!(delta_t1, 3_597_944_403_489);
        assert_eq!(likelihoods.len(), 2);
        let weights = &likelihoods[&pool()];
        assert_eq!(weights.len(), 100);
        assert_eq!((weights[0], weights[99]), (-1_065.253_4, -69.559_6));
        assert_eq!(total_stake, 54_003_425_994_184_880);
        assert_eq!((pulse_size, remaining), (1, 19));
        assert_eq!(accounts.len(), 140);
        assert_eq!(accounts[0].0, 0);
        assert_eq!(
            hex::encode(accounts[0].1.as_bytes()),
            "0123b5542fd40f6da331d246cf987914cf89dccd21faeeade9e0ce40"
        );

        let bytes = complete();
        let (update, n) = decode_reward_update(&bytes).unwrap();
        assert_eq!(n, bytes.len());
        let Some(HaskellRewardUpdate::Complete {
            fees,
            delta_treasury,
            delta_reserves,
            rewards,
            non_myopic,
        }) = update
        else {
            panic!("{update:?}")
        };
        assert_eq!((fees, delta_treasury), (0, 3_597_944_403_489));
        assert_eq!(delta_reserves, 3_620_085_599_809);
        assert_eq!(rewards.len(), 21);
        let ((tag, hash), of_pools) = &rewards[0];
        assert_eq!(
            (*tag, hex::encode(hash.as_bytes()).as_str()),
            (
                0,
                "1bd4abdab3e7761cf7a9dc62334c76dee4dbb6406e2d642d02bebec0"
            )
        );
        assert_eq!(of_pools, &[(true, pool(), 1_107_059_816)]);
        assert_eq!(non_myopic.reward_pot, 14_391_777_613_956);
        assert_eq!(non_myopic.likelihoods.len(), 2);
        assert_eq!(non_myopic.likelihoods[&pool()].len(), 100);
    }

    /// The pool of the devnet that made blocks.
    fn pool() -> Hash28 {
        Hash28::from_hex("dc6f55f44192b1b15afad370f93d5b4e11309c316c7258338e7aaadd").unwrap()
    }

    /// `RewardType` is 0 for a member's reward and 1 for the leader's.
    #[test]
    fn the_type_of_a_reward_is_decoded() {
        let reward = |kind: u8| {
            let mut bytes = vec![0x83, kind, 0x58, 28];
            bytes.extend(pool().as_bytes());
            bytes.push(0x05);
            decode_reward(&bytes).map(|(reward, n)| (reward, n == bytes.len()))
        };
        assert_eq!(reward(0).unwrap(), ((true, pool(), 5), true));
        assert_eq!(reward(1).unwrap(), ((false, pool(), 5), true));
        assert!(reward(2).is_err());
    }

    #[test]
    fn a_reward_update_that_stops_early_is_refused() {
        for bytes in [pulsing(), complete()] {
            for end in 0..bytes.len() {
                assert!(decode_reward_update(&bytes[..end]).is_err(), "at {end}");
            }
        }
    }

    /// Another number of fields, another tag, or the tag of the other form.
    #[test]
    fn a_reward_update_of_another_shape_is_refused() {
        // [[0, [8 fields], ..]] and [[1, [5 fields]]]
        for (bytes, changes) in [
            (
                pulsing(),
                vec![(0, 0x82), (1, 0x84), (2, 1), (2, 2), (3, 0x89)],
            ),
            (
                complete(),
                vec![(0, 0x82), (1, 0x83), (2, 0), (2, 2), (3, 0x86)],
            ),
        ] {
            assert!(decode_reward_update(&bytes).is_ok());
            for (at, byte) in changes {
                let mut bytes = bytes.clone();
                bytes[at] = byte;
                bytes.extend([0; 8]);
                assert!(decode_reward_update(&bytes).is_err(), "{byte:#x} at {at}");
            }
        }
    }
}
