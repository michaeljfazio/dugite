//! The operational certificate issue counter file: the number that the next certificate gets, and
//! the cold key it belongs to.
//!
//! A number that is used twice, or that jumps by more than one, gives a certificate with which the
//! pool's blocks are refused. So a file that is not exactly a counter is an error; there is no
//! number to assume.

use anyhow::{bail, Context, Result};
use std::path::Path;

const TYPE: &str = "NodeOperationalCertificateIssueCounter";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssueCounter {
    /// Number of the next certificate.
    pub number: u64,
    pub cold_vkey: [u8; 32],
}

impl IssueCounter {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the issue counter {}", path.display()))?;
        Self::parse(&text)
            .with_context(|| format!("{} is not a usable issue counter", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        #[derive(serde::Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            kind: String,
            #[serde(rename = "description")]
            _description: String,
            #[serde(rename = "cborHex")]
            cbor_hex: String,
        }
        let envelope: Envelope = serde_json::from_str(text)?;
        if envelope.kind != TYPE {
            bail!("expected type {TYPE}, found {}", envelope.kind);
        }
        let cbor = hex::decode(&envelope.cbor_hex).context("cborHex")?;
        let mut d = minicbor::Decoder::new(&cbor);
        if d.array()? != Some(2) {
            bail!("expected the CBOR list [number, cold key]");
        }
        let number = d.u64().context("the number")?;
        let key = d.bytes().context("the cold key")?;
        if d.position() != cbor.len() {
            bail!("bytes left over after the cold key");
        }
        // `[number, key]` is what cardano-cli writes. Counters from dugite-cli 2.8 and earlier
        // hold the key in a second CBOR byte string (0x58 0x20 and the key).
        let key = match key {
            [0x58, 0x20, key @ ..] if key.len() == 32 => key,
            key => key,
        };
        let cold_vkey = key
            .try_into()
            .map_err(|_| anyhow::anyhow!("the cold key has {} bytes, not 32", key.len()))?;
        Ok(Self { number, cold_vkey })
    }

    /// The file's text, as cardano-cli writes it.
    pub fn to_envelope(&self) -> String {
        // array(2), the number, bytes(32)
        let mut cbor = Vec::with_capacity(44);
        cbor.push(0x82);
        cbor.extend(minicbor::to_vec(self.number).expect("writing to a Vec cannot fail"));
        cbor.extend([0x58, 0x20]);
        cbor.extend(self.cold_vkey);
        let envelope = serde_json::json!({
            "type": TYPE,
            "description": format!("Next certificate issue number: {}", self.number),
            "cborHex": hex::encode(cbor),
        });
        format!("{envelope:#}")
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.to_envelope())
            .with_context(|| format!("cannot write the issue counter {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "52707842306c858510a9290c20b750382040bdb00f159e05872b0652b98872b8";

    fn file(kind: &str, cbor_hex: &str) -> String {
        serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex}).to_string()
    }

    fn key() -> [u8; 32] {
        hex::decode(KEY).unwrap().try_into().unwrap()
    }

    /// cborHex as cardano-cli 11.7 wrote it for `new-counter --counter-value 7`.
    #[test]
    fn a_counter_of_cardano_cli_is_read_and_written_back() {
        let cbor_hex = format!("82075820{KEY}");
        let counter = IssueCounter::parse(&file(TYPE, &cbor_hex)).unwrap();
        assert_eq!((counter.number, counter.cold_vkey), (7, key()));
        let written: serde_json::Value = serde_json::from_str(&counter.to_envelope()).unwrap();
        assert_eq!(written["cborHex"], cbor_hex);
        assert_eq!(written["type"], TYPE);
        assert_eq!(written["description"], "Next certificate issue number: 7");
    }

    /// The form dugite-cli wrote before: such a file must go on where it is.
    #[test]
    fn an_older_counter_of_dugite_is_read() {
        let counter = IssueCounter::parse(&file(TYPE, &format!("821903e858225820{KEY}"))).unwrap();
        assert_eq!((counter.number, counter.cold_vkey), (1000, key()));
    }

    #[test]
    fn numbers_of_every_size_survive() {
        for number in [
            0,
            23,
            24,
            255,
            256,
            65_536,
            u64::from(u32::MAX) + 1,
            u64::MAX,
        ] {
            let counter = IssueCounter {
                number,
                cold_vkey: key(),
            };
            assert_eq!(
                IssueCounter::parse(&counter.to_envelope()).unwrap(),
                counter
            );
        }
    }

    #[test]
    fn anything_else_is_an_error() {
        let good = format!("82075820{KEY}");
        let short = &KEY[2..];
        for bad in [
            file("StakePoolSigningKey_ed25519", &good),
            file(TYPE, ""),
            file(TYPE, "8200"),                        // no key
            file(TYPE, &format!("83075820{KEY}00")),   // three elements
            file(TYPE, &format!("9f075820{KEY}ff")),   // indefinite list
            file(TYPE, &format!("82205820{KEY}")),     // negative number
            file(TYPE, &format!("8261375820{KEY}")),   // number as text
            file(TYPE, &format!("{good}00")),          // trailing byte
            file(TYPE, &format!("8207581f{short}")),   // short key
            file(TYPE, &format!("82075821{KEY}00")),   // long key
            file(TYPE, &format!("820758225821{KEY}")), // not a wrapped key
            file(TYPE, &format!("0x{good}")),          // not hex
            good.clone(),                              // no envelope
            format!(r#"{{"type":"{TYPE}","description":""}}"#),
            format!(r#"{{"cborHex":"{good}","description":""}}"#),
            format!(r#"{{"type":"{TYPE}","cborHex":"{good}"}}"#),
            String::new(),
        ] {
            assert!(IssueCounter::parse(&bad).is_err(), "{bad}");
        }
    }
}
