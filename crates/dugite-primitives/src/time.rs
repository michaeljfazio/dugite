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

/// Slot length in seconds
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SlotLength(pub f64);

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
        let elapsed_ms = (self.0 as f64 * slot_length.0 * 1000.0) as i64;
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
        let elapsed = now
            .signed_duration_since(system_start.utc_time)
            .num_milliseconds();
        if elapsed < 0 {
            return None;
        }
        let slot_ms = (slot_length.0 * 1000.0) as i64;
        if slot_ms == 0 {
            return None;
        }
        Some(SlotNo((elapsed / slot_ms) as u64))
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
    SlotLength(1.0)
}

/// The Shelley genesis `slotLength`, held exactly, in microseconds.
///
/// cardano-ledger (rev 95b369053fd3) `eras/shelley/impl/src/Cardano/Ledger/Shelley/Genesis.hs`:
/// `sgSlotLength :: !NominalDiffTimeMicro` (L316), a `newtype NominalDiffTimeMicro =
/// NominalDiffTimeMicro Micro` whose `FromJSON` is derived from `Micro`'s (L264-267), read with
/// `obj .: "slotLength"` (L506). aeson's `FromJSON (Fixed a)` (aeson 2.2,
/// `Data/Aeson/Types/FromJSON.hs` L1730-1731) is
/// `withBoundedScientific' (pure . realToFrac)`: the value must be a JSON number (a string is
/// refused), a number whose base-10 exponent is over 1024 is refused (L796-803), and the decimal
/// is converted EXACTLY to microseconds, any finer digits floored (`Fixed`'s `fromRational`).
/// Consensus takes it as `mkSlotLength (fromNominalDiffTimeMicro sgSlotLength)`, and the era
/// history's wire form is `slotLengthToMillisec`, which truncates to milliseconds
/// (cardano-slotting `Cardano/Slotting/Time.hs` L156-165).
///
/// [`GenesisSlotLength::from_json_number`] reproduces that parse on the number's own text, never
/// through an `f64`. It refuses, beyond what Haskell refuses, a length that is not positive or
/// not a whole number of milliseconds, or that does not fit: every slot/time consumer in dugite
/// (the era history, the Plutus slot configuration, the forging clock) counts milliseconds, so a
/// sub-millisecond length could not be held exactly. A genesis is local configuration, not chain
/// data, so the refusal is at start-up and cannot halt a running node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GenesisSlotLength {
    micros: u64,
}

impl GenesisSlotLength {
    /// A whole number of seconds (every public network uses 1).
    pub const fn from_secs(secs: u64) -> Self {
        GenesisSlotLength {
            micros: secs * 1_000_000,
        }
    }

    /// The longest slot length dugite holds: `u32::MAX` milliseconds (about 49.7 days), so
    /// that every millisecond consumer, the Plutus `SlotConfig.slot_length: u32` among them,
    /// holds it without wrapping.
    pub const MAX_MICROS: u64 = u32::MAX as u64 * 1_000;

    /// A length in microseconds, refused unless it is positive, a whole number of
    /// milliseconds, and at most [`Self::MAX_MICROS`].
    pub fn from_micros(micros: u64) -> Result<Self, String> {
        if micros == 0 {
            return Err("slotLength must be positive".to_string());
        }
        if micros > Self::MAX_MICROS {
            return Err(format!(
                "slotLength {} s is too large: dugite holds at most {} s",
                Self::fmt_secs(micros),
                Self::fmt_secs(Self::MAX_MICROS)
            ));
        }
        if !micros.is_multiple_of(1_000) {
            return Err(format!(
                "slotLength {} s is not a whole number of milliseconds, which dugite cannot \
                 represent exactly",
                Self::fmt_secs(micros)
            ));
        }
        Ok(GenesisSlotLength { micros })
    }

    /// The length in microseconds (Haskell's `Micro`, as `GetGenesisConfig` carries it).
    pub const fn as_micros(self) -> u64 {
        self.micros
    }

    /// The length in milliseconds. Exact: a `GenesisSlotLength` is a whole number of
    /// milliseconds. For a length Haskell could hold, this is `slotLengthToMillisec`.
    pub const fn as_millis(self) -> u64 {
        self.micros / 1_000
    }

    /// The length in seconds as a float, for display and metrics only.
    pub fn as_secs_f64(self) -> f64 {
        self.micros as f64 / 1_000_000.0
    }

    fn fmt_secs(micros: u64) -> String {
        let (whole, frac) = (micros / 1_000_000, micros % 1_000_000);
        if frac == 0 {
            whole.to_string()
        } else {
            format!("{whole}.{}", format!("{frac:06}").trim_end_matches('0'))
        }
    }

    /// Parse the JSON number text of a genesis `slotLength` exactly, as described on the type.
    pub fn from_json_number(text: &str) -> Result<Self, String> {
        let bad = || format!("slotLength must be a JSON number, got {text}");
        let (negative, rest) = match text.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, text),
        };
        // RFC 8259: int [frac] [exp].
        let (mantissa, exponent) = match rest.find(['e', 'E']) {
            Some(i) => (&rest[..i], Some(&rest[i + 1..])),
            None => (rest, None),
        };
        let (int, frac) = match mantissa.split_once('.') {
            Some((i, f)) => (i, f),
            None => (mantissa, ""),
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(int) || (int.len() > 1 && int.starts_with('0')) {
            return Err(bad());
        }
        if mantissa.contains('.') && !digits(frac) {
            return Err(bad());
        }
        // The written exponent, saturated: anything past i64 is far outside every bound below.
        let written_exp: i64 = match exponent {
            None => 0,
            Some(e) => {
                let (sign, body) = match e.as_bytes().first() {
                    Some(b'-') => (-1i64, &e[1..]),
                    Some(b'+') => (1, &e[1..]),
                    _ => (1, e),
                };
                if !digits(body) {
                    return Err(bad());
                }
                let trimmed = body.trim_start_matches('0');
                if trimmed.len() > 18 {
                    sign * i64::MAX / 2
                } else {
                    sign * trimmed.parse::<i64>().unwrap_or(0)
                }
            }
        };
        // aeson's `Scientific`: coefficient = int ++ frac, base-10 exponent = written - |frac|.
        let coefficient = format!("{int}{frac}");
        let base10_exponent = written_exp.saturating_sub(frac.len() as i64);
        if base10_exponent > 1024 {
            return Err(format!(
                "slotLength {text}: its base-10 exponent {base10_exponent} is greater than \
                 1024, which cardano-node refuses"
            ));
        }
        // Microseconds = floor(coefficient * 10^(exponent + 6)), on the decimal digits.
        let coefficient = coefficient.trim_start_matches('0');
        let shift = base10_exponent + 6;
        let micro_digits: String = if coefficient.is_empty() {
            String::new()
        } else if shift >= 0 {
            if coefficient.len() as i64 + shift > 20 {
                return Err(format!("slotLength {text} is too large"));
            }
            format!("{coefficient}{}", "0".repeat(shift as usize))
        } else {
            let drop = shift.unsigned_abs();
            if drop >= coefficient.len() as u64 {
                String::new()
            } else {
                coefficient[..coefficient.len() - drop as usize].to_string()
            }
        };
        let micros: u64 = if micro_digits.is_empty() {
            0
        } else {
            micro_digits
                .parse()
                .map_err(|_| format!("slotLength {text} is too large"))?
        };
        if negative && !coefficient.is_empty() {
            return Err(format!("slotLength {text} must be positive"));
        }
        Self::from_micros(micros).map_err(|e| format!("{e} (genesis value {text})"))
    }
}

impl<'de> Deserialize<'de> for GenesisSlotLength {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw: Box<serde_json::value::RawValue> = Deserialize::deserialize(d)?;
        GenesisSlotLength::from_json_number(raw.get().trim()).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The genesis `slotLength` parse matches aeson's `FromJSON Micro`: exact decimals, the
    /// same refusals, and floors below a microsecond.
    #[test]
    fn genesis_slot_length_parses_like_haskell() {
        let ok = |t: &str| GenesisSlotLength::from_json_number(t).map(|s| s.as_micros());
        // The public networks, and the sub-second testnets cardano-cli can emit.
        assert_eq!(ok("1"), Ok(1_000_000));
        assert_eq!(ok("1.0"), Ok(1_000_000));
        assert_eq!(ok("1e0"), Ok(1_000_000));
        assert_eq!(ok("20"), Ok(20_000_000));
        assert_eq!(ok("0.2"), Ok(200_000));
        assert_eq!(ok("0.1"), Ok(100_000));
        assert_eq!(ok("2E-1"), Ok(200_000));
        assert_eq!(ok("0.25"), Ok(250_000));
        assert_eq!(ok("0.29"), Ok(290_000));
        // 1.001 is 1.00099999999999988987 as an f64, so `(f * 1e6) as u64` is 1 000 999 µs;
        // exact parsing keeps 1001 ms.
        assert_eq!(ok("1.001"), Ok(1_001_000));
        assert_eq!(ok("0.001"), Ok(1_000));
        // Digits below a microsecond are floored (`Fixed`'s fromRational), not rounded.
        assert_eq!(ok("0.2000009"), Ok(200_000));
        assert_eq!(ok("0.0020009"), Ok(2_000));
        assert!(ok("0.0019999999")
            .unwrap_err()
            .contains("whole number of milliseconds"));
        // aeson's exponent bound: base-10 exponent over 1024 is refused, 1024 is not (that
        // one is then too large for dugite).
        let e = ok("1e1025").unwrap_err();
        assert!(e.contains("greater than 1024"), "{e}");
        let e = ok("1.0e1025").unwrap_err();
        assert!(e.contains("too large"), "{e}");
        // Not a JSON number: refused, as `withBoundedScientific` refuses a string.
        for t in [
            "\"1\"", "null", "true", "01", ".2", "1.", "1e", "+1", "0x1", "",
        ] {
            assert!(ok(t).is_err(), "{t}");
        }
        // dugite's own refusals: not positive, not a whole millisecond.
        for t in ["0", "-1", "-0", "0.0000001", "-0.2"] {
            assert!(ok(t).unwrap_err().contains("positive"), "{t}");
        }
        for t in ["0.0015", "0.2001", "0.0000019"] {
            let e = ok(t).unwrap_err();
            assert!(
                e.contains("whole number of milliseconds") || e.contains("positive"),
                "{t}: {e}"
            );
        }
        // Too large for a u32 of milliseconds: refused, the bound itself is held.
        let max = GenesisSlotLength::MAX_MICROS;
        assert_eq!(ok("4294967.295"), Ok(max));
        assert_eq!(
            GenesisSlotLength::from_micros(max).unwrap().as_millis(),
            u32::MAX as u64
        );
        for t in ["4294967.296", "4294968", "18446744073709.551615", "1e30"] {
            let e = ok(t).unwrap_err();
            assert!(e.contains("too large"), "{t}: {e}");
        }
        assert!(GenesisSlotLength::from_micros(max + 1_000).is_err());
        assert_eq!(GenesisSlotLength::from_secs(1).as_millis(), 1_000);
        assert_eq!(
            GenesisSlotLength::from_micros(200_000).unwrap().as_millis(),
            200
        );
    }

    /// Through serde, as the genesis file is read.
    #[test]
    fn genesis_slot_length_deserializes_from_the_number_text() {
        #[derive(Deserialize)]
        struct G {
            #[serde(rename = "slotLength")]
            slot_length: GenesisSlotLength,
        }
        let g: G = serde_json::from_str(r#"{"slotLength": 0.2}"#).unwrap();
        assert_eq!(g.slot_length.as_micros(), 200_000);
        let g: G = serde_json::from_str(r#"{"slotLength": 1}"#).unwrap();
        assert_eq!(g.slot_length, GenesisSlotLength::from_secs(1));
        assert!(serde_json::from_str::<G>(r#"{"slotLength": "1"}"#).is_err());
        assert!(serde_json::from_str::<G>(r#"{"slotLength": 0}"#).is_err());
    }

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
        let slot_len = SlotLength(1.0);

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
        assert_eq!(mainnet_slot_length().0, 1.0);
    }
}
