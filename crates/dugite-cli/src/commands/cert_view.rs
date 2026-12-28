//! `debug certificate view`: cardano-cli 11.7.0.0's friendly certificate
//! rendering.
//!
//! Source (IntersectMBO/cardano-cli, tag `cardano-cli-11.7.0.0`):
//! - `EraIndependent/Debug/CertificateView/Run.hs` — the certificate is read
//!   as a `"Certificate"` text envelope, trying the Dijkstra decoder first and
//!   then Conway ("which also reads registration certificates without a
//!   deposit"); the first era that reads it wins.
//! - `Compatible/Json/Friendly.hs` `renderConwayCertificate` /
//!   `renderDijkstraCertificate` / `friendlyPoolParams` / `delegateeJson` —
//!   the JSON shape, rendered by `Cardano.CLI.Json.Encode` (see
//!   [`super::friendly`]).
//!
//! Decoding follows cardano-ledger 95b369053fd3: Dijkstra drops the
//! deposit-less registration/unregistration certificates (tags 0 and 1), and
//! its pool parameters carry an optional BLS key after the VRF key hash
//! (`decodeStakePoolParamsFlat`, `libs/cardano-ledger-core/src/Cardano/Ledger/
//! State/StakePool.hs`: an array or `null` there is the BLS slot, anything
//! else means it is absent).

use anyhow::{anyhow, bail, Result};
use minicbor::data::Type;
use minicbor::Decoder;
use serde_json::{json, Map, Value};
use std::path::Path;

use super::friendly::{encode_json, encode_yaml};
use super::ledger_json::list;

/// Which ledger era's certificate decoder read the bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CertEra {
    Conway,
    Dijkstra,
}

/// A decoded pool registration's parameters, keeping the raw bytes of every
/// field so a re-encode can reproduce them exactly.
#[derive(Clone, Debug)]
pub struct PoolParams {
    pub operator: Vec<u8>,
    pub vrf: Vec<u8>,
    /// `(public key, proof of possession)`.
    pub bls: Option<(Vec<u8>, Vec<u8>)>,
    pub pledge: u64,
    pub cost: u64,
    /// Raw CBOR of the margin (tag 30 rational), and its reduced value.
    pub margin_raw: Vec<u8>,
    pub margin: (u64, u64),
    pub reward_account: Vec<u8>,
    /// Owners as decoded (the ledger holds them in a `Set`).
    pub owners: Vec<Vec<u8>>,
    /// Raw CBOR of each relay.
    pub relays_raw: Vec<Vec<u8>>,
    pub relays: Vec<Value>,
    pub metadata_raw: Vec<u8>,
    pub metadata: Option<(String, Vec<u8>)>,
}

/// The types that cardano-cli 11.7.0.0 takes for a certificate, in `build-raw` and in
/// `debug certificate view`. It writes the first; dugite-cli also wrote the other two.
const CERTIFICATE_TYPES: [&str; 3] = ["Certificate", "CertificateConway", "CertificateShelley"];

/// Read a certificate's text envelope from a file, or stdin for `-`.
pub fn read_certificate_envelope(path: &Path) -> Result<Vec<u8>> {
    let content = if path == Path::new("-") {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        s
    } else {
        std::fs::read_to_string(path).map_err(|e| anyhow!("{}: {e}", path.display()))?
    };
    let env: Value = serde_json::from_str(&content)
        .map_err(|e| anyhow!("{}: not a text envelope: {e}", path.display()))?;
    let ty = env["type"]
        .as_str()
        .ok_or_else(|| anyhow!("{}: text envelope has no \"type\"", path.display()))?;
    if !CERTIFICATE_TYPES.contains(&ty) {
        bail!(
            "{}: TextEnvelope type error:  Expected one of: {} Actual: {ty}",
            path.display(),
            CERTIFICATE_TYPES.join(", ")
        );
    }
    let hex_str = env["cborHex"]
        .as_str()
        .ok_or_else(|| anyhow!("{}: text envelope has no \"cborHex\"", path.display()))?;
    hex::decode(hex_str).map_err(|e| anyhow!("{}: invalid cborHex: {e}", path.display()))
}

/// Decode a certificate as `readCertificate` does: Dijkstra first, then
/// Conway. Returns the era that read it and the friendly `(key, value)`.
pub fn view_certificate(cbor: &[u8]) -> Result<(CertEra, String, Value)> {
    let dijkstra = render(cbor, CertEra::Dijkstra);
    if let Ok((k, v)) = dijkstra {
        return Ok((CertEra::Dijkstra, k, v));
    }
    match render(cbor, CertEra::Conway) {
        Ok((k, v)) => Ok((CertEra::Conway, k, v)),
        Err(conway) => bail!(
            "the certificate could not be decoded in any era: Dijkstra: {}; Conway: {conway}",
            dijkstra.unwrap_err()
        ),
    }
}

/// The number of fields after a certificate's tag. An empty array has no
/// tag at all (`8003` would otherwise read the next item as the tag and
/// underflow).
fn fields_after_tag(n: u64) -> Result<u64> {
    n.checked_sub(1)
        .ok_or_else(|| anyhow!("certificate: empty array"))
}

fn bytes_len(d: &mut Decoder<'_>, len: usize, what: &str) -> Result<Vec<u8>> {
    let b = d.bytes()?.to_vec();
    if b.len() != len {
        bail!("{what}: expected {len} bytes, got {}", b.len());
    }
    Ok(b)
}

/// `[0, keyhash] / [1, scripthash]` → `(is_script, hash)`.
fn credential(d: &mut Decoder<'_>) -> Result<(bool, Vec<u8>)> {
    expect_array(d, 2, "credential")?;
    let tag = d.u8()?;
    let h = bytes_len(d, 28, "credential hash")?;
    match tag {
        0 => Ok((false, h)),
        1 => Ok((true, h)),
        t => bail!("credential: invalid tag {t}"),
    }
}

/// Ledger `Credential` `ToJSON`.
fn credential_json((is_script, h): &(bool, Vec<u8>)) -> Value {
    if *is_script {
        json!({"scriptHash": hex::encode(h)})
    } else {
        json!({"keyHash": hex::encode(h)})
    }
}

/// Ledger `DRep` `ToJSON`.
fn drep_json(d: &mut Decoder<'_>) -> Result<Value> {
    let n = d.array()?;
    let tag = d.u8()?;
    let v = match (tag, n) {
        (0, Some(2)) => format!("drep-keyHash-{}", hex::encode(bytes_len(d, 28, "drep")?)),
        (1, Some(2)) => format!("drep-scriptHash-{}", hex::encode(bytes_len(d, 28, "drep")?)),
        (2, Some(1)) => "drep-alwaysAbstain".to_string(),
        (3, Some(1)) => "drep-alwaysNoConfidence".to_string(),
        _ => bail!("drep: invalid encoding"),
    };
    Ok(Value::String(v))
}

fn expect_array(d: &mut Decoder<'_>, n: u64, what: &str) -> Result<()> {
    match d.array()? {
        Some(len) if len == n => Ok(()),
        other => bail!("{what}: expected array of {n}, got {other:?}"),
    }
}

fn coin(d: &mut Decoder<'_>) -> Result<u64> {
    Ok(d.u64()?)
}

/// `anchor / nil` → JSON (`Anchor` `ToJSON`) or `null`.
fn nullable_anchor(d: &mut Decoder<'_>) -> Result<Value> {
    if d.datatype()? == Type::Null {
        d.null()?;
        return Ok(Value::Null);
    }
    expect_array(d, 2, "anchor")?;
    let url = d.str()?.to_string();
    let h = bytes_len(d, 32, "anchor data hash")?;
    Ok(json!({"dataHash": hex::encode(h), "url": url}))
}

fn bech32(hrp: &str, data: &[u8]) -> Result<String> {
    Ok(bech32::encode::<bech32::Bech32>(
        bech32::Hrp::parse(hrp)?,
        data,
    )?)
}

/// `serialiseAddress` of a reward account: `stake` on mainnet, else
/// `stake_test`.
pub(super) fn reward_account_bech32(ra: &[u8]) -> Result<String> {
    if ra.len() != 29 || (ra[0] & 0xe0) != 0xe0 {
        bail!("invalid reward account");
    }
    let hrp = if ra[0] & 0x0f == 1 {
        "stake"
    } else {
        "stake_test"
    };
    bech32(hrp, ra)
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn relay_json(d: &mut Decoder<'_>) -> Result<Value> {
    let n = d.array()?;
    let tag = d.u8()?;
    let port = |d: &mut Decoder<'_>| -> Result<Value> {
        if d.datatype()? == Type::Null {
            d.null()?;
            Ok(Value::Null)
        } else {
            Ok(json!(d.u16()?))
        }
    };
    match (tag, n) {
        (0, Some(4)) => {
            let p = port(d)?;
            let v4 = if d.datatype()? == Type::Null {
                d.null()?;
                Value::Null
            } else {
                let b = bytes_len(d, 4, "IPv4")?;
                json!(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string())
            };
            let v6 = if d.datatype()? == Type::Null {
                d.null()?;
                Value::Null
            } else {
                // cardano-ledger-binary >= 1.9.1: four big-endian... encoded
                // as four 32-bit words, each little-endian on the wire.
                let b = bytes_len(d, 16, "IPv6")?;
                let mut o = [0u8; 16];
                for w in 0..4 {
                    for k in 0..4 {
                        o[w * 4 + k] = b[w * 4 + (3 - k)];
                    }
                }
                json!(std::net::Ipv6Addr::from(o).to_string())
            };
            Ok(json!({"single host address": {"IPv4": v4, "IPv6": v6, "port": p}}))
        }
        (1, Some(3)) => {
            let p = port(d)?;
            let dns = d.str()?.to_string();
            Ok(json!({"single host name": {"dnsName": dns, "port": p}}))
        }
        (2, Some(2)) => {
            let dns = d.str()?.to_string();
            Ok(json!({"multi host name": {"dnsName": dns}}))
        }
        _ => bail!("relay: invalid encoding"),
    }
}

/// `decodeStakePoolParamsFlat`, after the certificate tag. `remaining` is the
/// number of array elements left in the certificate.
fn pool_params(d: &mut Decoder<'_>, remaining: u64, era: CertEra) -> Result<PoolParams> {
    let operator = bytes_len(d, 28, "pool operator")?;
    let vrf = bytes_len(d, 32, "vrf key hash")?;
    let mut fields = 9u64;
    let mut bls = None;
    if era == CertEra::Dijkstra {
        match d.datatype()? {
            Type::Array | Type::ArrayIndef => {
                expect_array(d, 2, "BlsKey")?;
                let pk = bytes_len(d, 192, "BLS public key")?;
                let pop = bytes_len(d, 96, "BLS proof of possession")?;
                if !dugite_crypto::leios::are_points(&pk, &pop) {
                    bail!("BLS key: not on the curve");
                }
                bls = Some((pk, pop));
                fields = 10;
            }
            Type::Null => {
                d.null()?;
                fields = 10;
            }
            _ => {}
        }
    }
    if remaining != fields {
        bail!(
            "pool registration: expected {} fields, got {remaining}",
            fields + 1
        );
    }
    let pledge = coin(d)?;
    let cost = coin(d)?;
    let margin_raw = {
        let start = d.position();
        let t = d.tag()?;
        if t.as_u64() != 30 {
            bail!("margin: expected tag 30");
        }
        expect_array(d, 2, "margin")?;
        let n = d.u64()?;
        let m = d.u64()?;
        if m == 0 || n > m {
            bail!("margin: not a unit interval");
        }
        let g = gcd(n, m);
        (d.input()[start..d.position()].to_vec(), (n / g, m / g))
    };
    let reward_account = d.bytes()?.to_vec();
    reward_account_bech32(&reward_account)?;
    if d.datatype()? == Type::Tag && d.tag()?.as_u64() != 258 {
        bail!("pool owners: unexpected tag");
    }
    // Both lists are indefinite above 23 entries.
    let owners = list(d, |d| bytes_len(d, 28, "pool owner"))?;
    let (relays, relays_raw) = list(d, |d| {
        let start = d.position();
        let relay = relay_json(d)?;
        Ok((relay, d.input()[start..d.position()].to_vec()))
    })?
    .into_iter()
    .unzip();
    let md_start = d.position();
    let metadata = if d.datatype()? == Type::Null {
        d.null()?;
        None
    } else {
        expect_array(d, 2, "pool metadata")?;
        let url = d.str()?.to_string();
        let h = d.bytes()?.to_vec();
        Some((url, h))
    };
    let metadata_raw = d.input()[md_start..d.position()].to_vec();
    Ok(PoolParams {
        operator,
        vrf,
        bls,
        pledge,
        cost,
        margin_raw: margin_raw.0,
        margin: margin_raw.1,
        reward_account,
        owners,
        relays_raw,
        relays,
        metadata_raw,
        metadata,
    })
}

/// Decode `cbor` as a single certificate of `era`, including its full
/// consumption.
pub fn decode_pool_registration(cbor: &[u8], era: CertEra) -> Result<Option<PoolParams>> {
    let mut d = Decoder::new(cbor);
    let n = d
        .array()?
        .ok_or_else(|| anyhow!("indefinite certificate"))?;
    if d.u64()? != 3 {
        return Ok(None);
    }
    let p = pool_params(&mut d, fields_after_tag(n)?, era)?;
    if d.position() != cbor.len() {
        bail!("trailing bytes after certificate");
    }
    Ok(Some(p))
}

/// `friendlyPoolParams`.
pub fn pool_params_json(p: &PoolParams) -> Result<Value> {
    let mut owners: Vec<&Vec<u8>> = p.owners.iter().collect();
    owners.sort();
    owners.dedup();
    let mut m = Map::new();
    m.insert("pool id".into(), json!(bech32("pool", &p.operator)?));
    m.insert("vrf key hash".into(), json!(hex::encode(&p.vrf)));
    m.insert("pledge".into(), json!(p.pledge));
    m.insert("cost".into(), json!(p.cost));
    m.insert(
        "margin".into(),
        json!(format!("{}/{}", p.margin.0, p.margin.1)),
    );
    m.insert(
        "reward account".into(),
        json!(reward_account_bech32(&p.reward_account)?),
    );
    m.insert(
        "owners".into(),
        Value::Array(owners.iter().map(|o| json!(hex::encode(o))).collect()),
    );
    m.insert("relays".into(), Value::Array(p.relays.clone()));
    m.insert(
        "metadata".into(),
        match &p.metadata {
            None => Value::Null,
            Some((url, h)) => json!({"hash": hex::encode(h), "url": url}),
        },
    );
    if let Some((pk, pop)) = &p.bls {
        m.insert(
            "bls key".into(),
            json!({"blsPossessionProof": hex::encode(pop), "blsPubKey": hex::encode(pk)}),
        );
    }
    Ok(Value::Object(m))
}

/// The certificate as cardano-cli shows it: its name, and what it has.
pub(super) fn render(cbor: &[u8], era: CertEra) -> Result<(String, Value)> {
    let mut d = Decoder::new(cbor);
    let n = d
        .array()?
        .ok_or_else(|| anyhow!("indefinite certificate"))?;
    let tag = d.u64()?;
    let want = |len: u64| -> Result<()> {
        if n != len {
            bail!("certificate tag {tag}: expected array of {len}, got {n}");
        }
        Ok(())
    };
    let stake = |c: &(bool, Vec<u8>)| credential_json(c);
    let (key, value) = match tag {
        0 | 1 if era == CertEra::Conway => {
            want(2)?;
            let c = credential(&mut d)?;
            let k = if tag == 0 {
                "Stake address registration"
            } else {
                "Stake address deregistration"
            };
            (k, json!({"stake credential": stake(&c)}))
        }
        2 => {
            want(3)?;
            let c = credential(&mut d)?;
            let pool = bytes_len(&mut d, 28, "pool key hash")?;
            (
                "Stake address delegation",
                json!({"stake credential": stake(&c),
                       "delegatee": {"delegatee type": "stake", "key hash": hex::encode(pool)}}),
            )
        }
        3 => {
            let p = pool_params(&mut d, fields_after_tag(n)?, era)?;
            (
                "Pool registration",
                json!({"pool params": pool_params_json(&p)?}),
            )
        }
        4 => {
            want(3)?;
            let pool = bytes_len(&mut d, 28, "pool key hash")?;
            let epoch = d.u64()?;
            (
                "Pool retirement",
                json!({"stake pool key hash": hex::encode(pool), "epoch": epoch}),
            )
        }
        7 | 8 => {
            want(3)?;
            let c = credential(&mut d)?;
            let amount = coin(&mut d)?;
            if tag == 7 {
                (
                    "Stake address registration",
                    json!({"stake credential": stake(&c), "deposit": amount}),
                )
            } else {
                (
                    "Stake address deregistration",
                    json!({"stake credential": stake(&c), "refund": amount}),
                )
            }
        }
        9 => {
            want(3)?;
            let c = credential(&mut d)?;
            let drep = drep_json(&mut d)?;
            (
                "Stake address delegation",
                json!({"stake credential": stake(&c),
                       "delegatee": {"delegatee type": "vote", "DRep": drep}}),
            )
        }
        10 => {
            want(4)?;
            let c = credential(&mut d)?;
            let pool = bytes_len(&mut d, 28, "pool key hash")?;
            let drep = drep_json(&mut d)?;
            (
                "Stake address delegation",
                json!({"stake credential": stake(&c),
                       "delegatee": {"delegatee type": "stake vote",
                                     "key hash": hex::encode(pool), "DRep": drep}}),
            )
        }
        11 => {
            want(4)?;
            let c = credential(&mut d)?;
            let pool = bytes_len(&mut d, 28, "pool key hash")?;
            let dep = coin(&mut d)?;
            (
                "Stake address registration and delegation",
                json!({"stake credential": stake(&c), "deposit": dep,
                       "delegatee": {"delegatee type": "stake", "key hash": hex::encode(pool)}}),
            )
        }
        12 => {
            want(4)?;
            let c = credential(&mut d)?;
            let drep = drep_json(&mut d)?;
            let dep = coin(&mut d)?;
            (
                "Stake address registration and delegation",
                json!({"stake credential": stake(&c), "deposit": dep,
                       "delegatee": {"delegatee type": "vote", "DRep": drep}}),
            )
        }
        13 => {
            want(5)?;
            let c = credential(&mut d)?;
            let pool = bytes_len(&mut d, 28, "pool key hash")?;
            let drep = drep_json(&mut d)?;
            let dep = coin(&mut d)?;
            (
                "Stake address registration and delegation",
                json!({"stake credential": stake(&c), "deposit": dep,
                       "delegatee": {"delegatee type": "stake vote",
                                     "key hash": hex::encode(pool), "DRep": drep}}),
            )
        }
        14 => {
            want(3)?;
            let cold = credential(&mut d)?;
            let hot = credential(&mut d)?;
            if cold.0 {
                (
                    "Cold committee authorization",
                    json!({"script hash": hex::encode(&cold.1), "hot credential": credential_json(&hot)}),
                )
            } else if hot.0 {
                (
                    "Hot committee authorization",
                    json!({"script hash": hex::encode(&hot.1), "cold credential": credential_json(&cold)}),
                )
            } else {
                (
                    "Constitutional committee member hot key registration",
                    json!({"cold key hash": hex::encode(&cold.1), "hot key hash": hex::encode(&hot.1)}),
                )
            }
        }
        15 => {
            want(3)?;
            let cold = credential(&mut d)?;
            let anchor = nullable_anchor(&mut d)?;
            if cold.0 {
                (
                    "Cold committee resignation",
                    json!({"script hash": hex::encode(&cold.1), "anchor": anchor}),
                )
            } else {
                (
                    "Constitutional committee cold key resignation",
                    json!({"cold key hash": hex::encode(&cold.1), "anchor": anchor}),
                )
            }
        }
        16 => {
            want(4)?;
            let c = credential(&mut d)?;
            let dep = coin(&mut d)?;
            let anchor = nullable_anchor(&mut d)?;
            (
                "DRep registration certificate",
                json!({"deposit": dep, "DRep credential": credential_json(&c), "anchor": anchor}),
            )
        }
        17 => {
            want(3)?;
            let c = credential(&mut d)?;
            let refund = coin(&mut d)?;
            (
                "DRep unregistration certificate",
                json!({"refund": refund, "DRep credential": credential_json(&c)}),
            )
        }
        18 => {
            want(3)?;
            let c = credential(&mut d)?;
            let anchor = nullable_anchor(&mut d)?;
            (
                "DRep certificate update",
                json!({"DRep credential": credential_json(&c), "anchor": anchor}),
            )
        }
        t => bail!("unknown certificate tag {t} for this era"),
    };
    if d.position() != cbor.len() {
        bail!("trailing bytes after certificate");
    }
    Ok((key.to_string(), value))
}

/// The `debug certificate view` command.
pub fn run_view(certificate_file: &Path, yaml: bool, out_file: Option<&Path>) -> Result<()> {
    let cbor = read_certificate_envelope(certificate_file)?;
    let (_era, key, value) = view_certificate(&cbor)?;
    let mut top = Map::new();
    top.insert(key, value);
    let top = Value::Object(top);
    let text = if yaml {
        encode_yaml(&top)
    } else {
        encode_json(&top)
    };
    match out_file {
        Some(p) => std::fs::write(p, text.as_bytes())?,
        None => {
            use std::io::Write;
            let mut so = std::io::stdout().lock();
            so.write_all(text.as_bytes())?;
            so.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[]` followed by `3`: an empty certificate array must be a decode
    /// error, not an underflow panic when the next item is read as the
    /// pool-registration tag.
    #[test]
    fn empty_certificate_array_is_an_error() {
        let cbor = [0x80, 0x03];
        assert!(view_certificate(&cbor).is_err());
        assert!(decode_pool_registration(&cbor, CertEra::Conway).is_err());
        assert!(decode_pool_registration(&cbor, CertEra::Dijkstra).is_err());
    }

    /// A pool registration with `n` owners and `n` relays, their lists definite or not.
    fn registration(n: usize, indefinite: bool) -> Vec<u8> {
        let list = |entries: Vec<u8>| {
            if indefinite {
                [&[0x9f][..], &entries, &[0xff]].concat()
            } else {
                [&[0x98, n as u8][..], &entries].concat()
            }
        };
        let owner = |i: usize| [&[0x58, 0x1c][..], &[i as u8; 28]].concat();
        let relay = |i: usize| [&[0x82, 2, 0x63][..], format!("{i:03}").as_bytes()].concat();
        [
            &[0x8a, 3, 0x58, 0x1c][..],
            &[2; 28],
            &[0x58, 0x20],
            &[3; 32],
            &[0, 0, 0xd8, 0x1e, 0x82, 1, 2, 0x58, 0x1d, 0xe0],
            &[4; 28],
            &[0xd9, 1, 2],
            &list((0..n).flat_map(owner).collect()),
            &list((0..n).flat_map(relay).collect()),
            &[0xf6],
        ]
        .concat()
    }

    /// The ledger writes owners and relays with an indefinite length above 23. Both forms are
    /// read, and a certificate is written again in the form of its size.
    #[test]
    fn a_pool_with_more_than_23_owners_and_relays_is_shown() {
        for n in [1usize, 23, 24, 100] {
            for indefinite in [false, true] {
                let cbor = registration(n, indefinite);
                for era in [CertEra::Conway, CertEra::Dijkstra] {
                    let pool = decode_pool_registration(&cbor, era).unwrap().unwrap();
                    let shown = pool_params_json(&pool).unwrap();
                    let owners = shown["owners"].as_array().unwrap();
                    let relays = shown["relays"].as_array().unwrap();
                    assert_eq!((owners.len(), relays.len()), (n, n));
                    let last = format!("{:03}", n - 1);
                    assert_eq!(relays[n - 1]["multi host name"]["dnsName"], json!(last));

                    let written =
                        super::super::sub_transaction::encode_pool_registration(&pool, None)
                            .unwrap();
                    let mut want = registration(n, n > 23);
                    if n <= 23 {
                        // The shortest head, `80 + n` for `98 n`.
                        let head = [0x98, n as u8];
                        for before in [&[0xd9, 1, 2][..], &[n as u8 - 1; 28]] {
                            let at = (0..want.len())
                                .find(|&i| want[i..].starts_with(&[before, &head].concat()))
                                .unwrap()
                                + before.len();
                            drop(want.splice(at..at + 2, [0x80 | n as u8]));
                        }
                    }
                    assert_eq!(hex::encode(written), hex::encode(want), "{n}, {indefinite}");
                }
            }
        }
        let cut = registration(24, true);
        assert!(decode_pool_registration(&cut[..cut.len() - 2], CertEra::Conway).is_err());
    }
}
