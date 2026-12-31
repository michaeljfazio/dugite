//! `transaction calculate-min-fee`, as cardano-cli 11.7 computes it: cardano-ledger's
//! `estimateMinFeeTx`, on the size that the transaction has with all its witnesses.

use super::tx_file::{TxEra, SUB_TRANSACTIONS};
use super::tx_metadata::{parse_json, Json};
use anyhow::{bail, Context, Result};
use minicbor::Decoder;
use num_bigint::BigInt;
use std::path::Path;

/// `[key, signature]` of a verification key witness: `82`, `5820` and the key, `5840` and the
/// signature.
const KEY_WITNESS: u64 = 1 + 34 + 66;
/// cardano-api's `calculateByronWitnessFees` takes this for each Byron witness, apart from the rest.
const BYRON_WITNESS: u64 = 145;
/// Up to Conway reference scripts get dearer by a fifth with every 25600 bytes. Dijkstra has
/// parameters for both.
const REFERENCE_SCRIPT_TIER: u32 = 25_600;

/// A protocol parameters file. A parameter that is missing is an error: there is no number to
/// assume.
pub(super) struct Parameters(Json);

impl Parameters {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the protocol parameters {}", path.display()))?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let parameters = Self(parse_json(text).map_err(|e| anyhow::anyhow!("{e}"))?);
        // cardano-cli reads the file as a whole, whichever parameters the command needs.
        parameters.fee_rules()?;
        parameters.coins_per_utxo_byte()?;
        Ok(parameters)
    }

    fn has(&self, name: &str) -> bool {
        matches!(&self.0, Json::Object(fields) if fields.contains_key(name))
    }

    /// The parameter `name`, a whole number.
    pub fn whole(&self, name: &str) -> Result<u64> {
        whole(&self.0, name)
    }

    pub fn coins_per_utxo_byte(&self) -> Result<u64> {
        whole(&self.0, "utxoCostPerByte")
    }

    pub fn fee_rules(&self) -> Result<FeeRules> {
        let prices = get(&self.0, "executionUnitPrices")?;
        Ok(FeeRules {
            per_byte: whole(&self.0, "txFeePerByte")?,
            fixed: whole(&self.0, "txFeeFixed")?,
            memory: ratio(prices, "priceMemory")?,
            steps: ratio(prices, "priceSteps")?,
            reference_script_byte: ratio(&self.0, "minFeeRefScriptCostPerByte")?,
            reference_script_tier: match self.has("refScriptCostStride") {
                true => u32::try_from(whole(&self.0, "refScriptCostStride")?)
                    .ok()
                    .filter(|stride| *stride > 0)
                    .context("the protocol parameter \"refScriptCostStride\" is out of range")?,
                false => REFERENCE_SCRIPT_TIER,
            },
            reference_script_growth: match self.has("refScriptCostMultiplier") {
                true => ratio(&self.0, "refScriptCostMultiplier")?,
                false => (6.into(), 5.into()),
            },
        })
    }
}

fn get<'a>(json: &'a Json, name: &str) -> Result<&'a Json> {
    match json {
        Json::Object(fields) => fields.get(name),
        _ => None,
    }
    .with_context(|| format!("the protocol parameters have no \"{name}\""))
}

/// The exact value of a JSON number, as numerator and denominator. `None` if it has an exponent or
/// decimals beyond a hundred places.
pub(super) fn exact(literal: &str) -> Option<(BigInt, BigInt)> {
    let lower = literal.to_ascii_lowercase();
    let (mantissa, exponent) = lower.split_once('e').unwrap_or((&lower, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits: BigInt = format!("{whole}{fraction}").parse().ok()?;
    let exponent = i64::from(exponent.parse::<i32>().ok()?) - i64::try_from(fraction.len()).ok()?;
    if exponent.unsigned_abs() > 100 {
        return None;
    }
    let power = BigInt::from(10).pow(exponent.unsigned_abs() as u32);
    Some(match exponent < 0 {
        true => (digits, power),
        false => (digits * power, 1.into()),
    })
}

fn ratio(json: &Json, name: &str) -> Result<(BigInt, BigInt)> {
    let Json::Number(literal) = get(json, name)? else {
        bail!("the protocol parameter \"{name}\" is not a number");
    };
    exact(literal)
        .filter(|(numerator, _)| *numerator >= BigInt::from(0))
        .with_context(|| format!("the protocol parameter \"{name}\" is {literal}"))
}

fn whole(json: &Json, name: &str) -> Result<u64> {
    let (numerator, denominator) = ratio(json, name)?;
    let value = &numerator / &denominator;
    if &value * &denominator != numerator {
        bail!("the protocol parameter \"{name}\" is not a whole number");
    }
    value
        .try_into()
        .with_context(|| format!("the protocol parameter \"{name}\" is too large"))
}

pub(super) struct FeeRules {
    per_byte: u64,
    fixed: u64,
    memory: (BigInt, BigInt),
    steps: (BigInt, BigInt),
    reference_script_byte: (BigInt, BigInt),
    /// `refScriptCostStride`
    reference_script_tier: u32,
    /// `refScriptCostMultiplier`
    reference_script_growth: (BigInt, BigInt),
}

/// The parts of a transaction that its fee depends on.
pub(super) struct Measured {
    /// Size of the body without the fee in it
    body: u64,
    /// The fee in the body
    fee: u64,
    /// Size of the witness set without the verification key witnesses: the entries and the map's
    /// head
    witnesses: u64,
    /// The verification key witnesses that are there
    signed: u64,
    auxiliary_data: u64,
    memory: u64,
    steps: u64,
}

/// The era of the transaction, or the body of one, in a file with this `type`.
pub(super) fn check_type(file_type: Option<&str>) -> Result<TxEra> {
    match file_type {
        Some(
            "TxBodyConway" | "Tx ConwayEra" | "Unwitnessed Tx ConwayEra" | "Witnessed Tx ConwayEra",
        ) => Ok(TxEra::Conway),
        Some("Tx DijkstraEra" | "Unwitnessed Tx DijkstraEra" | "Witnessed Tx DijkstraEra") => {
            Ok(TxEra::Dijkstra)
        }
        Some(other) => bail!(
            "a file of type \"{other}\" is not supported, only a Conway or a Dijkstra transaction"
        ),
        None => bail!("the file has no \"type\""),
    }
}

impl Measured {
    /// `body` is a transaction body, or a whole transaction. dugite-cli keeps the scripts of a body
    /// (a witness set) and its auxiliary data beside it.
    pub fn new(body: &[u8], scripts: Option<&[u8]>, auxiliary_data: Option<&[u8]>) -> Result<Self> {
        let (body, witnesses, auxiliary_data) = match Decoder::new(body).datatype()? {
            minicbor::data::Type::Array | minicbor::data::Type::ArrayIndef => {
                match elements(body)?[..] {
                    // Without the flag it costs the same: cardano-cli puts it in, and a Dijkstra
                    // transaction has none.
                    [body, witnesses, _, auxiliary_data] | [body, witnesses, auxiliary_data] => {
                        (body, Some(witnesses), auxiliary_data)
                    }
                    _ => bail!("a transaction has four parts"),
                }
            }
            // `null` without auxiliary data
            _ => (body, scripts, auxiliary_data.unwrap_or(&[0xf6])),
        };
        let mut measured = Self {
            body: body.len() as u64,
            fee: 0,
            witnesses: 1,
            signed: 0,
            auxiliary_data: auxiliary_data.len() as u64,
            memory: 0,
            steps: 0,
        };
        let mut fee = None;
        for (key, value) in entries(body)? {
            if key == 2 {
                fee = Some(Decoder::new(value).u64()?);
            }
            // The transaction pays for the scripts of its sub-transactions as well
            // (cardano-ledger 12.0.1 `Dijkstra/Tx.hs` L496-501).
            if key == SUB_TRANSACTIONS {
                for sub in elements(value)? {
                    let [_, witnesses, _] = elements(sub)?[..] else {
                        bail!("a sub-transaction has three parts");
                    };
                    for (_, redeemers) in entries(witnesses)?.iter().filter(|(key, _)| *key == 5) {
                        measured.add_units(redeemers)?;
                    }
                }
            }
        }
        // The body counts with the bytes that it has. cardano-cli writes a body anew that has sets
        // without the tag 258, and with the tag: its fee is then higher, by three bytes for each
        // such set (132 lovelace at 44 for a byte).
        measured.fee = fee.context("the transaction body has no fee")?;
        measured.body -= size_of(measured.fee);
        for (key, value) in witnesses.map(entries).transpose()?.unwrap_or_default() {
            let size = match key {
                0 => {
                    measured.signed = elements(value)?.len() as u64;
                    continue;
                }
                // Byron witnesses and scripts: the ledger writes these sets anew, with their tag.
                1 | 2 | 3 | 6 | 7 | 8 => {
                    let elements = elements(value)?;
                    let size: usize = elements.iter().map(|element| element.len()).sum();
                    set_head(elements.len() as u64) + size as u64
                }
                _ => value.len() as u64,
            };
            measured.witnesses += 1 + size;
            if key == 5 {
                measured.add_units(value)?;
            }
        }
        Ok(measured)
    }

    /// Redeemers: `{[tag, index]: [data, [memory, steps]]}`, or a list of
    /// `[tag, index, data, [memory, steps]]`.
    fn add_units(&mut self, redeemers: &[u8]) -> Result<()> {
        let units = match redeemers.first().map(|head| head >> 5) {
            Some(5) => pairs(redeemers)?
                .into_iter()
                .map(|(_, value)| match elements(value)?[..] {
                    [_, units] => Ok(units),
                    _ => bail!("a redeemer is not data and execution units"),
                })
                .collect::<Result<Vec<_>>>()?,
            _ => elements(redeemers)?
                .into_iter()
                .map(|entry| match elements(entry)?[..] {
                    [_, _, _, units] => Ok(units),
                    _ => bail!("a redeemer does not have four parts"),
                })
                .collect::<Result<Vec<_>>>()?,
        };
        for units in units {
            let [memory, steps] = elements(units)?[..] else {
                bail!("execution units are not two numbers");
            };
            let too_many = "the execution units are too large";
            let (memory, steps) = (Decoder::new(memory).u64()?, Decoder::new(steps).u64()?);
            self.memory = self.memory.checked_add(memory).context(too_many)?;
            self.steps = self.steps.checked_add(steps).context(too_many)?;
        }
        Ok(())
    }

    /// The size with `more` key witnesses. As in the ledger, the flag for the scripts' validity
    /// does not count.
    fn size(&self, fee: u64, more: u64) -> Option<u64> {
        let keys = match self.signed.checked_add(more)? {
            0 => 0,
            n => (1 + set_head(n)).checked_add(n.checked_mul(KEY_WITNESS)?)?,
        };
        (1 + self.body + size_of(fee) + self.witnesses + self.auxiliary_data).checked_add(keys)
    }

    pub fn min_fee(
        &self,
        rules: &FeeRules,
        key_witnesses: u64,
        byron_witnesses: u64,
        reference_script_size: u32,
    ) -> Result<u64> {
        let scripts =
            self.execution_fee(rules) + reference_script_fee(rules, reference_script_size);
        let scripts = u64::try_from(scripts).context("the fee is too large")?;
        let for_fee = |fee: u64| -> Option<u64> {
            let size = self.size(fee, key_witnesses)?;
            let sized = rules.per_byte.checked_mul(size)?;
            sized.checked_add(rules.fixed)?.checked_add(scripts)
        };
        // The fee is part of the transaction, so of the size that it is for.
        let mut fee = self.fee;
        let shelley = loop {
            let next = for_fee(fee).context("the fee is too large")?;
            if next == fee {
                break fee;
            }
            fee = next;
        };
        byron_witnesses
            .checked_mul(BYRON_WITNESS)
            .and_then(|size| size.checked_mul(rules.per_byte)?.checked_add(shelley))
            .context("the fee is too large")
    }

    /// Rounded up.
    fn execution_fee(&self, rules: &FeeRules) -> BigInt {
        let ((memory, memory_unit), (steps, steps_unit)) = (&rules.memory, &rules.steps);
        let unit = memory_unit * steps_unit;
        let sum = memory * self.memory * steps_unit + steps * self.steps * memory_unit;
        (sum + &unit - 1) / unit
    }
}

/// Rounded down, once, after the last tier.
fn reference_script_fee(rules: &FeeRules, size: u32) -> BigInt {
    let (price, unit) = &rules.reference_script_byte;
    let (growth, per) = &rules.reference_script_growth;
    let (mut price, mut unit) = (price.clone(), unit.clone());
    let mut sum = BigInt::from(0);
    let mut left = size;
    while left > 0 {
        let tier = left.min(rules.reference_script_tier);
        sum += &price * tier;
        left -= tier;
        price *= growth;
        sum *= per;
        unit *= per;
    }
    sum / unit
}

/// The size of a set beside its elements: the tag, the list's head and, above 23 elements, its end.
fn set_head(elements: u64) -> u64 {
    3 + if elements > 23 { 2 } else { 1 }
}

/// How many bytes a number takes.
fn size_of(number: u64) -> u64 {
    match number {
        0..=0x17 => 1,
        0x18..=0xff => 2,
        0x100..=0xffff => 3,
        0x1_0000..=0xffff_ffff => 5,
        _ => 9,
    }
}

/// The bytes of the next CBOR value.
fn next<'a>(d: &mut Decoder<'a>) -> Result<&'a [u8]> {
    let start = d.position();
    d.skip()?;
    Ok(&d.input()[start..d.position()])
}

/// The `length` values that follow, or those up to the break. Nothing may come after them.
fn values<'a>(mut d: Decoder<'a>, length: Option<u64>) -> Result<Vec<&'a [u8]>> {
    let mut values = Vec::new();
    let end = d.input().len();
    loop {
        match length {
            Some(length) if values.len() as u64 == length => break,
            None if d.datatype()? == minicbor::data::Type::Break => {
                d.set_position(d.position() + 1);
                break;
            }
            _ => values.push(next(&mut d)?),
        }
    }
    if d.position() != end {
        bail!("there is more CBOR than expected");
    }
    Ok(values)
}

/// The elements of a list or a set, with or without the set's tag.
pub(super) fn elements(list: &[u8]) -> Result<Vec<&[u8]>> {
    let mut d = Decoder::new(list);
    if d.datatype()? == minicbor::data::Type::Tag {
        d.tag()?;
    }
    let length = d.array()?;
    values(d, length)
}

pub(super) fn pairs(map: &[u8]) -> Result<Vec<(&[u8], &[u8])>> {
    let mut d = Decoder::new(map);
    let length = match d.map()? {
        Some(length) => Some(length.checked_mul(2).context("a map is too long")?),
        None => None,
    };
    let values = values(d, length)?;
    if values.len() % 2 != 0 {
        bail!("a map has a key without a value");
    }
    Ok(values.chunks(2).map(|pair| (pair[0], pair[1])).collect())
}

/// The entries of a map with small numbers as keys.
pub(super) fn entries(map: &[u8]) -> Result<Vec<(u64, &[u8])>> {
    pairs(map)?
        .into_iter()
        .map(|(key, value)| Ok((Decoder::new(key).u64()?, value)))
        .collect()
}
