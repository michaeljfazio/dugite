//! `query kes-period-info`, as cardano-cli 11.7.0.0 computes and prints it
//! (`runQueryKesPeriodInfoCmd`, `EraBased/Query/Run.hs` L348 on; the JSON is
//! `QueryKesPeriodInfoOutput`, `Type/Output.hs` L35-98).
//!
//! The verdict is text and JSON only: cardano-cli exits 0 for an expired certificate or a
//! counter the chain refuses, and so does this command.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use dugite_primitives::hash::blake2b_224;

use super::query::{slot_to_utc, summary_for_slot, EraSummaryView};

const ENVELOPE_TYPE: &str = "NodeOperationalCertificate";

/// What the command needs from an operational certificate file.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OpCert {
    pub(super) counter: u64,
    pub(super) start_period: u64,
    /// The pool: the hash of the cold key that signed the certificate.
    pub(super) pool_id: [u8; 28],
}

/// `readFileTextEnvelope` for an `OperationalCertificate`:
/// `[[kes_vkey(32), counter, start period, signature(64)], cold_vkey(32)]`.
pub(super) fn read_op_cert(path: &std::path::Path) -> Result<OpCert> {
    let file = path.display();
    let content = std::fs::read_to_string(path).with_context(|| format!("{file}"))?;
    let envelope: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| anyhow::anyhow!("{file}: TextEnvelope aeson decode error: {e}"))?;
    let actual = envelope["type"].as_str().unwrap_or_default();
    if actual != ENVELOPE_TYPE {
        bail!("{file}: TextEnvelope type error:  Expected: {ENVELOPE_TYPE} Actual: {actual}");
    }
    let cbor = envelope["cborHex"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no cborHex"))
        .and_then(|text| Ok(hex::decode(text)?))
        .map_err(|e| anyhow::anyhow!("{file}: TextEnvelope decode error: {e}"))?;
    decode_op_cert(&cbor).map_err(|e| anyhow::anyhow!("{file}: TextEnvelope decode error: {e}"))
}

fn decode_op_cert(cbor: &[u8]) -> Result<OpCert> {
    let mut d = minicbor::Decoder::new(cbor);
    let array = |d: &mut minicbor::Decoder<'_>, len: u64| match d.array()? {
        Some(n) if n == len => Ok(()),
        _ => bail!("expected list of length {len}"),
    };
    let bytes = |d: &mut minicbor::Decoder<'_>, what: &str, len: usize| {
        let bytes = d.bytes()?.to_vec();
        if bytes.len() != len {
            bail!(
                "{what}: wrong length, expected {len} bytes but got {}",
                bytes.len()
            );
        }
        Ok(bytes)
    };
    array(&mut d, 2)?;
    array(&mut d, 4)?;
    bytes(&mut d, "KES verification key", 32)?;
    let counter = d.u64()?;
    let start_period = d.u64()?;
    bytes(&mut d, "signature", 64)?;
    let cold_key = bytes(&mut d, "cold verification key", 32)?;
    if d.position() != cbor.len() {
        bail!("bytes left over after the certificate");
    }
    Ok(OpCert {
        counter,
        start_period,
        pool_id: *blake2b_224(&cold_key).as_bytes(),
    })
}

/// The `GetGenesisConfig` fields the command uses.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct KesGenesis {
    pub(super) slots_per_kes_period: u64,
    pub(super) max_kes_evolutions: u64,
    /// Midnight of the system start's day, Unix seconds.
    start_day_unix: u64,
    /// The rest of the system start, microseconds.
    start_micros: u64,
}

/// `CompactGenesis`, `array(15)`: `[0]` systemStart `[year, day of year, picoseconds]`, `[6]`
/// slotsPerKESPeriod, `[7]` maxKESEvolutions. `d` stands at the array.
pub(super) fn parse_genesis_config(d: &mut minicbor::Decoder<'_>) -> Result<KesGenesis> {
    match d.array()? {
        Some(15) => {}
        other => bail!("GetGenesisConfig: expected array(15), got {other:?}"),
    }
    if d.array()? != Some(3) {
        bail!("GetGenesisConfig: systemStart is not [year, day of year, picoseconds]");
    }
    let (year, day_of_year, picos) = (d.u64()?, d.u64()?, d.u64()?);
    if !(1970..=9999).contains(&year) || !(1..=366).contains(&day_of_year) {
        bail!("GetGenesisConfig: systemStart is out of range: year {year}, day {day_of_year}");
    }
    // Days from 1970-01-01 to the first of January of `year`.
    let leap_days = |y: u64| y / 4 - y / 100 + y / 400;
    let days = (year - 1970) * 365 + leap_days(year - 1) - leap_days(1969) + day_of_year - 1;
    for _ in 1..6 {
        d.skip()?;
    }
    Ok(KesGenesis {
        slots_per_kes_period: d.u64()?,
        max_kes_evolutions: d.u64()?,
        start_day_unix: days * 86_400,
        start_micros: picos / 1_000_000,
    })
}

/// `OpCertIntervalInformation`.
#[derive(Debug, PartialEq, Eq)]
enum Interval {
    Within {
        slots_till_expiry: u64,
        /// `None` if the era history cannot date the expiry slot.
        expiry: Option<String>,
    },
    InTheFuture,
    Expired,
}

/// `OpCertNodeAndOnDiskCounterInformation`.
#[derive(Debug, PartialEq, Eq)]
enum Counter {
    Equal(u64),
    AheadByOne(u64),
    TooFarAhead(u64),
    Behind(u64),
    NoBlocksYet,
}

/// The command's answer.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct KesPeriodInfo {
    current_period: u64,
    start_period: u64,
    end_period: u64,
    interval: Interval,
    on_disk: u64,
    counter: Counter,
    max_kes_evolutions: u64,
    slots_per_kes_period: u64,
}

/// `tip` is `None` at genesis, which counts as slot 0. `counters` is the protocol state's
/// `praosStateOCertCounters`. The sums wrap as `Word64` does.
pub(super) fn kes_period_info(
    cert: &OpCert,
    genesis: &KesGenesis,
    history: &[EraSummaryView],
    tip: Option<u64>,
    counters: &BTreeMap<[u8; 28], u64>,
) -> Result<KesPeriodInfo> {
    let slots = genesis.slots_per_kes_period;
    let tip = tip.unwrap_or(0);
    let current = tip
        .checked_div(slots)
        .ok_or_else(|| anyhow::anyhow!("The node's genesis has slotsPerKESPeriod 0"))?;
    let start = cert.start_period;
    let end = start.wrapping_add(genesis.max_kes_evolutions);

    // `createOpCertIntervalInfo`: the end period itself is no longer valid.
    let interval = if start <= current && current < end {
        let expiry_slot = end.wrapping_mul(slots);
        Interval::Within {
            slots_till_expiry: expiry_slot.wrapping_sub(tip),
            expiry: slot_time(history, genesis, expiry_slot),
        }
    } else if start > current {
        Interval::InTheFuture
    } else {
        Interval::Expired
    };

    let counter = match counters.get(&cert.pool_id) {
        None => Counter::NoBlocksYet,
        Some(&node) if cert.counter < node => Counter::Behind(node),
        Some(&node) if cert.counter == node => Counter::Equal(node),
        Some(&node) if cert.counter - node == 1 => Counter::AheadByOne(node),
        Some(&node) => Counter::TooFarAhead(node),
    };

    Ok(KesPeriodInfo {
        current_period: current,
        start_period: start,
        end_period: end,
        interval,
        on_disk: cert.counter,
        counter,
        max_kes_evolutions: genesis.max_kes_evolutions,
        slots_per_kes_period: slots,
    })
}

/// `epochInfoSlotToUTCTime` over `toTentativeEpochInfo`: a slot past the era history's end is
/// dated as if its last era went on (`unsafeExtendSafeZone`).
fn slot_time(history: &[EraSummaryView], genesis: &KesGenesis, slot: u64) -> Option<String> {
    let era = summary_for_slot(history, slot).or_else(|| history.last())?;
    let micros = u128::from(genesis.start_micros)
        + era.start_time_pico / 1_000_000
        + u128::from(slot.checked_sub(era.start_slot)?) * u128::from(era.slot_length_ms) * 1_000;
    Some(slot_to_utc(
        u64::try_from(micros).ok()?,
        genesis.start_day_unix,
        1,
    ))
}

impl KesPeriodInfo {
    /// `renderOpCertIntervalInformation`, then `renderOpCertNodeAndOnDiskCounterInformation`.
    /// cardano-cli prints both to stdout whatever the output format or `--out-file`.
    pub(super) fn render_diagnostics(&self, op_cert_file: &std::path::Path) -> String {
        let file = op_cert_file.display();
        let (current, start, end) = (self.current_period, self.start_period, self.end_period);
        let interval = match &self.interval {
            Interval::Within { .. } => {
                "✓ Operational certificate's KES period is within the correct KES period interval"
                    .to_string()
            }
            Interval::InTheFuture => format!(
                "✗ Node operational certificate at: {file} has an incorrectly specified starting \
                 KES period. \n  Current KES period: {current}\n  Operational certificate's \
                 starting KES period: {start}\n  Operational certificate's expiry KES period: {end}"
            ),
            Interval::Expired => format!(
                "✗ Node operational certificate at: {file} has expired. \n  Current KES period: \
                 {current}\n  Operational certificate's expiry KES period: {end}"
            ),
        };
        let on_disk = format!(
            "  On disk operational certificate counter: {}",
            self.on_disk
        );
        let counter = match self.counter {
            Counter::Equal(_) => "✓ The operational certificate counter agrees with the node \
                                  protocol state counter"
                .to_string(),
            Counter::AheadByOne(_) => "✓ The operational certificate counter ahead of the node \
                                       protocol state counter by 1"
                .to_string(),
            Counter::TooFarAhead(node) => format!(
                "✗ The operational certificate counter too far ahead of the node protocol state \
                 counter in the operational certificate at: {file}\n{on_disk}\n  Protocol state \
                 counter: {node}"
            ),
            Counter::Behind(node) => format!(
                "✗ The protocol state counter is greater than the counter in the operational \
                 certificate at: {file}\n{on_disk}\n  Protocol state counter: {node}"
            ),
            Counter::NoBlocksYet => format!(
                "✗ No blocks minted so far with the operational certificate at: {file}\n{on_disk}"
            ),
        };
        format!("{interval}\n{counter}\n")
    }

    /// `Json.encodeJson`: aeson-pretty, 4 spaces, sorted keys, no final newline.
    pub(super) fn render_json(&self) -> String {
        let null = || "null".to_string();
        let (remaining, expiry) = match &self.interval {
            Interval::Within {
                slots_till_expiry,
                expiry,
            } => (
                slots_till_expiry.to_string(),
                expiry.as_ref().map_or_else(null, |t| format!("\"{t}\"")),
            ),
            Interval::InTheFuture | Interval::Expired => (null(), null()),
        };
        let node = match self.counter {
            Counter::Equal(n)
            | Counter::AheadByOne(n)
            | Counter::TooFarAhead(n)
            | Counter::Behind(n) => n.to_string(),
            Counter::NoBlocksYet => null(),
        };
        let fields = [
            ("qKesCurrentKesPeriod", self.current_period.to_string()),
            ("qKesEndKesInterval", self.end_period.to_string()),
            ("qKesKesKeyExpiry", expiry),
            ("qKesMaxKESEvolutions", self.max_kes_evolutions.to_string()),
            ("qKesNodeStateOperationalCertificateNumber", node),
            (
                "qKesOnDiskOperationalCertificateNumber",
                self.on_disk.to_string(),
            ),
            ("qKesRemainingSlotsInKesPeriod", remaining),
            (
                "qKesSlotsPerKesPeriod",
                self.slots_per_kes_period.to_string(),
            ),
            ("qKesStartKesInterval", self.start_period.to_string()),
        ]
        .map(|(key, value)| format!("    \"{key}\": {value}"));
        format!("{{\n{}\n}}", fields.join(",\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leap days, the day of the year and the time of day of the system start. The dates are
    /// the three public networks' (`config/*/shelley-genesis.json`), Unix times from `date -u`.
    #[test]
    fn genesis_config_system_start() {
        for (year, day, seconds, unix) in [
            // mainnet 2017-09-23T21:44:51Z, preprod 2022-06-01, preview 2022-10-25
            (2017, 266, 78_291, 1_506_203_091),
            (2022, 152, 0, 1_654_041_600),
            (2022, 298, 0, 1_666_656_000),
            // 2024-12-31 and 2025-01-01 either side of a leap year's end
            (2024, 366, 0, 1_735_603_200),
            (2025, 1, 0, 1_735_689_600),
        ] {
            let mut cbor = Vec::new();
            let mut e = minicbor::Encoder::new(&mut cbor);
            e.array(15).unwrap().array(3).unwrap();
            e.u64(year).unwrap().u64(day).unwrap();
            e.u64(seconds * 1_000_000_000_000).unwrap();
            for field in [0, 1, 2, 3, 4, 129_600, 62] {
                e.u64(field).unwrap();
            }
            let genesis = parse_genesis_config(&mut minicbor::Decoder::new(&cbor)).unwrap();
            assert_eq!(
                (genesis.slots_per_kes_period, genesis.max_kes_evolutions),
                (129_600, 62)
            );
            assert_eq!(
                genesis.start_day_unix + genesis.start_micros / 1_000_000,
                unix,
                "{year} {day}"
            );
        }
    }

    /// A start period near `u64::MAX` is in the future; its end wraps, nothing panics.
    #[test]
    fn a_huge_start_period_is_in_the_future() {
        let cert = OpCert {
            counter: u64::MAX,
            start_period: u64::MAX,
            pool_id: [0; 28],
        };
        let genesis = KesGenesis {
            slots_per_kes_period: 129_600,
            max_kes_evolutions: 62,
            start_day_unix: 0,
            start_micros: 0,
        };
        let counters = BTreeMap::from([([0; 28], 0)]);
        let info = kes_period_info(&cert, &genesis, &[], Some(5), &counters).unwrap();
        assert_eq!(info.interval, Interval::InTheFuture);
        assert_eq!(info.end_period, 61);
        assert_eq!(info.counter, Counter::TooFarAhead(0));
    }

    #[test]
    fn no_slots_per_kes_period_is_an_error() {
        let cert = OpCert {
            counter: 0,
            start_period: 0,
            pool_id: [0; 28],
        };
        let genesis = KesGenesis {
            slots_per_kes_period: 0,
            max_kes_evolutions: 62,
            start_day_unix: 0,
            start_micros: 0,
        };
        assert!(kes_period_info(&cert, &genesis, &[], Some(5), &BTreeMap::new()).is_err());
    }
}
