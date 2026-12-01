use serde::{Deserialize, Serialize};

/// Absolute slot number (monotonically increasing across all eras)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SlotNo(pub u64);

/// Epoch number
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EpochNo(pub u64);

/// Block number (height)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BlockNo(pub u64);

/// POSIX time in milliseconds (used in Plutus scripts)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PosixTimeMillis(pub i64);

/// Shelley-era time parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemStart {
    /// UTC time when the blockchain started (Byron genesis)
    pub utc_time: chrono::DateTime<chrono::Utc>,
}

/// Slot length in MICROSECONDS.
///
/// cardano-ledger holds `sgSlotLength` as a `NominalDiffTimeMicro` (a `Micro`, i.e.
/// fixed point with six decimals: `Shelley/Genesis.hs` L264-300 and L316 at rev
/// `95b369053fd3`), so a sub-second slot length such as `0.2` is valid and exact.
/// No float is involved anywhere on dugite's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SlotLength(pub u64);

impl SlotLength {
    pub const fn from_secs(secs: u64) -> Self {
        SlotLength(secs * 1_000_000)
    }

    pub const fn from_micros(micros: u64) -> Self {
        SlotLength(micros)
    }

    pub const fn micros(self) -> u64 {
        self.0
    }

    /// Whole milliseconds, truncated: `slotLengthToMillisec` (cardano-slotting
    /// `Time.hs` L156-163, `truncate . (* 1000)`), which is also what the wire writes
    /// for an era's slot length.
    pub const fn millis_truncated(self) -> u64 {
        self.0 / 1_000
    }
}

/// Why a genesis `slotLength` text was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotLengthParseError(pub String);

impl std::fmt::Display for SlotLengthParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SlotLengthParseError {}

/// Parse the JSON number text of a genesis `slotLength` into whole microseconds,
/// exactly (decimal arithmetic, no float).
///
/// Haskell reads `sgSlotLength :: NominalDiffTimeMicro` (a `Micro` = `Fixed E6`) through
/// aeson's `FromJSON (Fixed a)`, which converts the number with `fromRational`; that
/// FLOORS to the sixth decimal. So `0.2` is 200000 µs, `1` is 1000000 µs and
/// `0.1234567` is 123456 µs. A zero, negative or out-of-range value is refused: a
/// zero slot length would divide by zero in every slot/time conversion.
pub fn parse_slot_length_micros(text: &str) -> Result<SlotLength, SlotLengthParseError> {
    let err = |m: &str| SlotLengthParseError(format!("slotLength {text:?}: {m}"));
    let t = text.trim();
    if t.starts_with('-') {
        return Err(err("must be positive"));
    }
    let t = t.strip_prefix('+').unwrap_or(t);
    let (mantissa, exp) = match t.find(['e', 'E']) {
        Some(i) => (
            &t[..i],
            t[i + 1..].parse::<i32>().map_err(|_| err("bad exponent"))?,
        ),
        None => (t, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(err("not a decimal number"));
    }
    // value = digits * 10^(exp - frac_len); micros = floor(value * 10^6).
    let digits: String = format!("{int_part}{frac_part}");
    let digits = digits.trim_start_matches('0');
    let shift: i64 = i64::from(exp) - frac_part.len() as i64 + 6;
    let micros: u128 = if digits.is_empty() {
        0
    } else if shift >= 0 {
        let d: u128 = digits.parse().map_err(|_| err("out of range"))?;
        let scale = 10u128
            .checked_pow(u32::try_from(shift).map_err(|_| err("out of range"))?)
            .ok_or_else(|| err("out of range"))?;
        d.checked_mul(scale).ok_or_else(|| err("out of range"))?
    } else {
        let drop = (-shift) as usize;
        if drop >= digits.len() {
            0
        } else {
            digits[..digits.len() - drop]
                .parse()
                .map_err(|_| err("out of range"))?
        }
    };
    let micros = u64::try_from(micros).map_err(|_| err("out of range"))?;
    if micros == 0 {
        return Err(err("must be positive (at least one microsecond)"));
    }
    Ok(SlotLength(micros))
}

/// Epoch length in slots
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct EpochLength(pub u64);

impl SlotNo {
    pub fn to_epoch(self, epoch_length: EpochLength) -> EpochNo {
        EpochNo(self.0 / epoch_length.0)
    }

    pub fn slot_in_epoch(self, epoch_length: EpochLength) -> u64 {
        self.0 % epoch_length.0
    }

    pub fn to_posix_time(
        self,
        system_start: &SystemStart,
        slot_length: SlotLength,
    ) -> PosixTimeMillis {
        // Exact: slots * micros, floored to whole milliseconds at the end.
        let elapsed_ms = (u128::from(self.0) * u128::from(slot_length.0) / 1_000) as i64;
        PosixTimeMillis(system_start.utc_time.timestamp_millis() + elapsed_ms)
    }
}

impl SlotNo {
    /// Compute the current slot number from wall-clock time.
    ///
    /// Returns the slot corresponding to `now` given the chain's system start
    /// and slot length. Returns `None` if `now` is before system start.
    pub fn from_wall_clock(
        now: chrono::DateTime<chrono::Utc>,
        system_start: &SystemStart,
        slot_length: SlotLength,
    ) -> Option<Self> {
        let elapsed_micros = now
            .signed_duration_since(system_start.utc_time)
            .num_microseconds()?;
        if elapsed_micros < 0 || slot_length.0 == 0 {
            return None;
        }
        Some(SlotNo(elapsed_micros as u64 / slot_length.0))
    }
}

impl BlockNo {
    pub fn next(self) -> Self {
        BlockNo(self.0 + 1)
    }
}

impl std::fmt::Display for SlotNo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "slot:{}", self.0)
    }
}

impl std::fmt::Display for EpochNo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "epoch:{}", self.0)
    }
}

impl std::fmt::Display for BlockNo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "block:{}", self.0)
    }
}

/// Mainnet system start (September 23, 2017)
pub fn mainnet_system_start() -> SystemStart {
    use chrono::TimeZone;
    SystemStart {
        // Safety: this is a known valid date constant (Cardano mainnet genesis)
        utc_time: chrono::Utc
            .with_ymd_and_hms(2017, 9, 23, 21, 44, 51)
            .unwrap(),
    }
}

/// Mainnet Shelley epoch length (432000 slots = 5 days)
pub fn mainnet_epoch_length() -> EpochLength {
    EpochLength(432000)
}

/// Mainnet slot length (1 second since Shelley)
pub fn mainnet_slot_length() -> SlotLength {
    SlotLength::from_secs(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slot_to_epoch() {
        let epoch_len = EpochLength(432000);
        assert_eq!(SlotNo(0).to_epoch(epoch_len), EpochNo(0));
        assert_eq!(SlotNo(431999).to_epoch(epoch_len), EpochNo(0));
        assert_eq!(SlotNo(432000).to_epoch(epoch_len), EpochNo(1));
        assert_eq!(SlotNo(864000).to_epoch(epoch_len), EpochNo(2));
    }

    #[test]
    fn test_slot_in_epoch() {
        let epoch_len = EpochLength(86400); // Preview testnet
        assert_eq!(SlotNo(0).slot_in_epoch(epoch_len), 0);
        assert_eq!(SlotNo(86399).slot_in_epoch(epoch_len), 86399);
        assert_eq!(SlotNo(86400).slot_in_epoch(epoch_len), 0);
        assert_eq!(SlotNo(86401).slot_in_epoch(epoch_len), 1);
    }

    #[test]
    fn test_slot_to_posix_time() {
        let sys_start = mainnet_system_start();
        let slot_len = mainnet_slot_length();
        let t = SlotNo(0).to_posix_time(&sys_start, slot_len);
        assert_eq!(t, PosixTimeMillis(sys_start.utc_time.timestamp_millis()));

        let t100 = SlotNo(100).to_posix_time(&sys_start, slot_len);
        assert_eq!(
            t100.0 - t.0,
            100_000 // 100 slots * 1 second * 1000 ms
        );
    }

    #[test]
    fn test_block_no_next() {
        assert_eq!(BlockNo(0).next(), BlockNo(1));
        assert_eq!(BlockNo(999).next(), BlockNo(1000));
    }

    #[test]
    fn test_display_formats() {
        assert_eq!(format!("{}", SlotNo(12345)), "slot:12345");
        assert_eq!(format!("{}", EpochNo(500)), "epoch:500");
        assert_eq!(format!("{}", BlockNo(42)), "block:42");
    }

    #[test]
    fn test_ordering() {
        assert!(SlotNo(1) < SlotNo(2));
        assert!(EpochNo(0) < EpochNo(1));
        assert!(BlockNo(100) > BlockNo(99));
    }

    #[test]
    fn test_from_wall_clock() {
        use chrono::TimeZone;
        let sys_start = SystemStart {
            utc_time: chrono::Utc.with_ymd_and_hms(2022, 11, 1, 0, 0, 0).unwrap(),
        };
        let slot_len = SlotLength::from_secs(1);

        // Exactly at system start = slot 0
        let now = sys_start.utc_time;
        assert_eq!(
            SlotNo::from_wall_clock(now, &sys_start, slot_len),
            Some(SlotNo(0))
        );

        // 100 seconds after start = slot 100
        let now = sys_start.utc_time + chrono::Duration::seconds(100);
        assert_eq!(
            SlotNo::from_wall_clock(now, &sys_start, slot_len),
            Some(SlotNo(100))
        );

        // Before system start = None
        let now = sys_start.utc_time - chrono::Duration::seconds(1);
        assert_eq!(SlotNo::from_wall_clock(now, &sys_start, slot_len), None);

        // Non-integer slot boundary (1.5 seconds in, 1-second slots) = slot 1
        let now = sys_start.utc_time + chrono::Duration::milliseconds(1500);
        assert_eq!(
            SlotNo::from_wall_clock(now, &sys_start, slot_len),
            Some(SlotNo(1))
        );
    }

    #[test]
    fn test_mainnet_constants() {
        let sys = mainnet_system_start();
        assert_eq!(sys.utc_time.timestamp(), 1506203091); // 2017-09-23T21:44:51Z
        assert_eq!(mainnet_epoch_length().0, 432000);
        assert_eq!(mainnet_slot_length().0, 1_000_000);
    }

    /// `sgSlotLength :: NominalDiffTimeMicro` is read through aeson's `Fixed E6`, which
    /// floors at the sixth decimal (`Shelley/Genesis.hs` L264-300, cardano-ledger
    /// `95b369053fd3`).
    #[test]
    fn test_parse_slot_length_micros() {
        let p = |t: &str| parse_slot_length_micros(t).map(|s| s.0);
        assert_eq!(p("1"), Ok(1_000_000));
        assert_eq!(p("1.0"), Ok(1_000_000));
        assert_eq!(p("0.2"), Ok(200_000));
        assert_eq!(p("0.1"), Ok(100_000));
        assert_eq!(p("20"), Ok(20_000_000));
        assert_eq!(p("0.000001"), Ok(1));
        assert_eq!(p("0.1234567"), Ok(123_456), "floored at the sixth decimal");
        assert_eq!(p("2e-1"), Ok(200_000));
        assert_eq!(p("1E0"), Ok(1_000_000));
        assert_eq!(p("12.5e-3"), Ok(12_500));
        assert!(
            p("0").is_err() && p("0.0000004").is_err(),
            "zero is refused"
        );
        assert!(p("-1").is_err() && p("abc").is_err() && p("").is_err() && p("1e400").is_err());
        assert_eq!(SlotLength(200_000).millis_truncated(), 200);
        assert_eq!(SlotLength(12_500).millis_truncated(), 12);
    }

    #[test]
    fn test_subsecond_slot_math_is_exact() {
        use chrono::TimeZone;
        let sys_start = SystemStart {
            utc_time: chrono::Utc.with_ymd_and_hms(2022, 11, 1, 0, 0, 0).unwrap(),
        };
        let len = SlotLength(200_000); // 0.2 s
        assert_eq!(
            SlotNo(5).to_posix_time(&sys_start, len).0 - sys_start.utc_time.timestamp_millis(),
            1_000
        );
        let now = sys_start.utc_time + chrono::Duration::milliseconds(1_000);
        assert_eq!(
            SlotNo::from_wall_clock(now, &sys_start, len),
            Some(SlotNo(5))
        );
        let now = sys_start.utc_time + chrono::Duration::milliseconds(999);
        assert_eq!(
            SlotNo::from_wall_clock(now, &sys_start, len),
            Some(SlotNo(4))
        );
    }
}
