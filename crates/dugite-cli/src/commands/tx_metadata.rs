//! Transaction metadata for `transaction build` / `build-raw`.
//!
//! Matches cardano-api 11.12.0.0 (`Cardano.Api.Tx.Internal.TxMetadata`), the
//! version cardano-cli 11.7.0.0 and cardano-node 11.2.2 ship, and the way
//! cardano-cli 11.7.0.0 reads metadata files (`Cardano.CLI.Read`,
//! `readTxMetadata` / `readFileTxMetadata`):
//!
//! * `--metadata-json-file` goes through `metadataFromJson` with the chosen
//!   schema (`TxMetadataJsonNoSchema` by default, or
//!   `TxMetadataJsonDetailedSchema` with `--json-metadata-detailed-schema`).
//!   Each top-level key is a metadata label (a `Word64`); the value is
//!   converted per schema and range-checked item by item.
//! * `--metadata-cbor-file` is decoded as `Map Word64 Metadatum` at the
//!   Shelley protocol version and then checked with `validateTxMetadata`.
//! * Several files are merged with `mconcat`: a left-biased union, so for a
//!   clashing label the file given first on the command line wins.
//!
//! The auxiliary data is then built by cardano-api's `toAuxiliaryData`, which
//! for Alonzo and later eras is `mkAlonzoTxAuxData`, encoded by the ledger as
//! `#6.259({0: metadata})` (cardano-ledger-alonzo 1.18.0.0,
//! `Cardano.Ledger.Alonzo.TxAuxData`, `EncCBOR (AlonzoTxAuxDataRaw era)`).
//! Empty metadata produces no auxiliary data at all.
//!
//! Error texts are cardano-cli's, so that a script that greps for them sees
//! the same thing from both tools.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The largest metadata integer magnitude, `2^64 - 1`.
const MAX_MAGNITUDE: u128 = u64::MAX as u128;

/// `txMetadataTextStringMaxByteLength` and `txMetadataByteStringMaxLength`.
const MAX_STRING_BYTES: usize = 64;

/// Nesting bound for the recursive readers, converters and encoders.
///
/// cardano-cli has no bound of its own. In CBOR every nesting level costs at
/// least one byte (a one-element array head), so metadata nested deeper than
/// the transaction size limit cannot be submitted at all. `maxTxSize` is
/// 16384 bytes on mainnet today; this bound is four times that, so it refuses
/// nothing a transaction of up to 64 KiB could carry.
pub const MAX_DEPTH: usize = 65_536;

/// The same bound for JSON input. The detailed schema spends two JSON levels
/// (an object and its `list`/`map` array) on each metadata level, plus one
/// for the top-level object, so a JSON document may nest twice as deep.
pub const MAX_JSON_DEPTH: usize = 2 * MAX_DEPTH + 1;

/// Stack for the thread that reads, converts and encodes metadata. Every step
/// recurses once per nesting level (dropping the parsed values does too), so
/// the stack must hold `MAX_JSON_DEPTH` frames of the deepest of them in an
/// unoptimised build. The reservation is virtual: only the pages a deep input
/// actually touches are committed.
const METADATA_STACK_BYTES: usize = 1 << 30;

/// The JSON decoding failure cardano-cli reports for input that is not valid
/// UTF-8 once JSON escapes are applied (a lone UTF-16 surrogate, say).
const INVALID_UTF8: &str =
    "Cannot decode input: Data.Text.Internal.Encoding.decodeUtf8: Invalid UTF-8 stream";

// ─── Command-line arguments ────────────────────────────────────────────────

/// Which JSON-to-metadata mapping to use (`TxMetadataJsonSchema`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonSchema {
    /// `TxMetadataJsonNoSchema`, cardano-cli's default.
    NoSchema,
    /// `TxMetadataJsonDetailedSchema`.
    Detailed,
}

/// The format of one metadata file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataFileKind {
    Json,
    Cbor,
}

/// One `--metadata-json-file` / `--metadata-cbor-file` argument.
///
/// `seq` records the order in which clap parsed the argument. cardano-cli
/// keeps both flags in a single list, in command-line order, and that order
/// decides which file wins a clashing label. clap stores the two flags in
/// separate vectors, so the order is recovered from `seq`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataFileArg {
    pub seq: u64,
    pub kind: MetadataFileKind,
    pub path: PathBuf,
}

static METADATA_ARG_SEQ: AtomicU64 = AtomicU64::new(0);

fn metadata_file_arg(kind: MetadataFileKind, s: &str) -> Result<MetadataFileArg, String> {
    Ok(MetadataFileArg {
        seq: METADATA_ARG_SEQ.fetch_add(1, Ordering::Relaxed),
        kind,
        path: PathBuf::from(s),
    })
}

/// clap value parser for `--metadata-json-file`.
pub fn parse_metadata_json_file_arg(s: &str) -> Result<MetadataFileArg, String> {
    metadata_file_arg(MetadataFileKind::Json, s)
}

/// clap value parser for `--metadata-cbor-file`.
pub fn parse_metadata_cbor_file_arg(s: &str) -> Result<MetadataFileArg, String> {
    metadata_file_arg(MetadataFileKind::Cbor, s)
}

// ─── The metadata value ────────────────────────────────────────────────────

/// `TxMetadataValue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Metadatum {
    /// An integer in `-(2^64) .. 2^64` (wide enough for every CBOR integer
    /// and for the first out-of-range JSON values). Values outside
    /// `-(2^64-1) .. 2^64-1` are refused by validation.
    Int(i128),
    /// An integer from JSON too large for `Int`: `digits` followed by
    /// `zeros` zeros, rendered only if the range error needs it. Never
    /// survives validation.
    BigInt {
        negative: bool,
        digits: String,
        zeros: u64,
    },
    Bytes(Vec<u8>),
    Text(String),
    List(Vec<Metadatum>),
    Map(Vec<(Metadatum, Metadatum)>),
}

/// `TxMetadata`: label to value. A `BTreeMap` so labels encode in ascending
/// order, like the Haskell `Map Word64`.
pub type TxMetadata = BTreeMap<u64, Metadatum>;

// ─── Reading metadata files (cardano-cli `readTxMetadata`) ────────────────

/// Read and merge the metadata files and build the auxiliary data, as
/// [`read_tx_metadata`] and [`auxiliary_data_cbor`] do, on a thread whose
/// stack holds [`MAX_DEPTH`] levels of nesting. cardano-cli accepts metadata
/// nested far deeper than the default stack allows a recursive reader.
pub fn build_auxiliary_data(
    schema: JsonSchema,
    files: &[MetadataFileArg],
) -> anyhow::Result<Option<Vec<u8>>> {
    // No metadata, no auxiliary data, and no worker: reserving the big stack
    // can itself fail (`ulimit -v` below it, or strict overcommit), and that
    // must never break a build that carries no metadata.
    if files.is_empty() {
        return Ok(None);
    }
    #[cfg(test)]
    WORKER_SPAWNS.with(|n| n.set(n.get() + 1));
    with_nesting_stack(|| {
        read_tx_metadata(schema, files)
            .map(|md| auxiliary_data_cbor(&md))
            .map_err(|e| anyhow::anyhow!("{e:#}"))
    })?
}

/// Run `f` on a thread whose stack holds [`MAX_JSON_DEPTH`] levels of nesting.
pub(super) fn with_nesting_stack<T: Send>(f: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("nested-input".into())
            .stack_size(METADATA_STACK_BYTES)
            .spawn_scoped(scope, f)?;
        Ok(match worker.join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        })
    })
}

#[cfg(test)]
thread_local! {
    /// How many metadata workers [`build_auxiliary_data`] has started from
    /// this thread. Per thread, so concurrently running tests cannot see
    /// each other's spawns.
    static WORKER_SPAWNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Read every metadata file in command-line order and merge them like
/// cardano-cli's `mconcat`: for a label given in more than one file, the
/// first file wins.
pub fn read_tx_metadata(
    schema: JsonSchema,
    files: &[MetadataFileArg],
) -> anyhow::Result<TxMetadata> {
    let mut ordered: Vec<&MetadataFileArg> = files.iter().collect();
    ordered.sort_by_key(|f| f.seq);
    let mut merged = TxMetadata::new();
    for file in ordered {
        let one = read_metadata_file(schema, file.kind, &file.path)?;
        for (label, value) in one {
            merged.entry(label).or_insert(value);
        }
    }
    Ok(merged)
}

fn read_metadata_file(
    schema: JsonSchema,
    kind: MetadataFileKind,
    path: &Path,
) -> anyhow::Result<TxMetadata> {
    let bytes = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("Error reading metadata file {}: {e}", path.display()))?;
    match kind {
        MetadataFileKind::Json => {
            let text = std::str::from_utf8(&bytes).map_err(|_| anyhow::anyhow!(INVALID_UTF8))?;
            let json = parse_json(text).map_err(|e| {
                if e == INVALID_UTF8 {
                    anyhow::anyhow!(INVALID_UTF8)
                } else {
                    anyhow::anyhow!("Error decoding JSON metadata file {}: {e}", path.display())
                }
            })?;
            metadata_from_json(schema, &json).map_err(anyhow::Error::msg)
        }
        MetadataFileKind::Cbor => {
            let md = metadata_from_cbor(&bytes).map_err(anyhow::Error::msg)?;
            validate_tx_metadata(&md).map_err(anyhow::Error::msg)?;
            Ok(md)
        }
    }
}

// ─── Auxiliary data ────────────────────────────────────────────────────────

/// The auxiliary data cardano-api builds for this metadata in the Alonzo and
/// later eras: `#6.259({0: metadata})`, or nothing when the metadata is
/// empty (`guard (not (Map.null ms && null ss))` in `toAuxiliaryData`).
pub fn auxiliary_data_cbor(md: &TxMetadata) -> Option<Vec<u8>> {
    if md.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    head(&mut out, 6, 259);
    head(&mut out, 5, 1);
    head(&mut out, 0, 0);
    encode_metadata_map(&mut out, md);
    Some(out)
}

/// The metadata map alone, as `serialiseToCBOR` writes `TxMetadata`.
pub fn encode_metadata_map(out: &mut Vec<u8>, md: &TxMetadata) {
    head(out, 5, md.len() as u64);
    for (label, value) in md {
        head(out, 0, *label);
        encode_metadatum(out, value);
    }
}

/// `encodeMetadatum` (cardano-ledger-core `Cardano.Ledger.Metadata`):
/// shortest-form integers and definite-length strings, lists and maps.
fn encode_metadatum(out: &mut Vec<u8>, value: &Metadatum) {
    match value {
        Metadatum::Int(n) => encode_int(out, *n),
        // Validation refuses these before anything is encoded; they are only
        // encoded as map keys while sorting, where a placeholder suffices.
        Metadatum::BigInt {
            negative,
            digits,
            zeros,
        } => {
            head(out, 6, if *negative { 3 } else { 2 });
            head(out, 2, digits.len() as u64 + zeros);
            out.extend_from_slice(digits.as_bytes());
        }
        Metadatum::Bytes(b) => {
            head(out, 2, b.len() as u64);
            out.extend_from_slice(b);
        }
        Metadatum::Text(t) => {
            head(out, 3, t.len() as u64);
            out.extend_from_slice(t.as_bytes());
        }
        Metadatum::List(xs) => {
            head(out, 4, xs.len() as u64);
            for x in xs {
                encode_metadatum(out, x);
            }
        }
        Metadatum::Map(kvs) => {
            head(out, 5, kvs.len() as u64);
            for (k, v) in kvs {
                encode_metadatum(out, k);
                encode_metadatum(out, v);
            }
        }
    }
}

fn encode_int(out: &mut Vec<u8>, n: i128) {
    if n >= 0 {
        match u64::try_from(n) {
            Ok(v) => head(out, 0, v),
            // 2^64 and up: only reachable for refused values used as sort
            // keys; encode as a bignum like `encodeInteger`.
            Err(_) => {
                head(out, 6, 2);
                let bytes = (n as u128).to_be_bytes();
                let first = bytes.iter().position(|b| *b != 0).unwrap_or(15);
                head(out, 2, (16 - first) as u64);
                out.extend_from_slice(&bytes[first..]);
            }
        }
    } else {
        let m = -1 - n;
        match u64::try_from(m) {
            Ok(v) => head(out, 1, v),
            Err(_) => {
                head(out, 6, 3);
                let bytes = (m as u128).to_be_bytes();
                let first = bytes.iter().position(|b| *b != 0).unwrap_or(15);
                head(out, 2, (16 - first) as u64);
                out.extend_from_slice(&bytes[first..]);
            }
        }
    }
}

/// A CBOR head in its shortest form.
pub(super) fn head(out: &mut Vec<u8>, major: u8, val: u64) {
    let m = major << 5;
    if val < 24 {
        out.push(m | val as u8);
    } else if val <= u8::MAX as u64 {
        out.push(m | 24);
        out.push(val as u8);
    } else if val <= u16::MAX as u64 {
        out.push(m | 25);
        out.extend_from_slice(&(val as u16).to_be_bytes());
    } else if val <= u32::MAX as u64 {
        out.push(m | 26);
        out.extend_from_slice(&(val as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&val.to_be_bytes());
    }
}

// ─── Validation (`validateTxMetadataValue`) ────────────────────────────────

/// `validateTxMetadataValue`, in its fold order. With `first_only` the walk
/// stops at the first error, which is all `metadataFromJson` reports.
fn range_errors(value: &Metadatum, errs: &mut Vec<String>, first_only: bool) {
    if first_only && !errs.is_empty() {
        return;
    }
    match value {
        Metadatum::Int(n) => {
            if n.unsigned_abs() > MAX_MAGNITUDE {
                errs.push(number_out_of_range(&n.to_string()));
            }
        }
        Metadatum::BigInt {
            negative,
            digits,
            zeros,
        } => {
            let mut s = String::new();
            if *negative {
                s.push('-');
            }
            s.push_str(digits);
            s.extend(std::iter::repeat_n('0', *zeros as usize));
            errs.push(number_out_of_range(&s));
        }
        Metadatum::Bytes(b) => {
            if b.len() > MAX_STRING_BYTES {
                errs.push(format!(
                    "Byte string metadata value must consist of at most {MAX_STRING_BYTES} \
                     bytes, but it consists of {} bytes.",
                    b.len()
                ));
            }
        }
        Metadatum::Text(t) => {
            if t.len() > MAX_STRING_BYTES {
                errs.push(format!(
                    "Text string metadata value must consist of at most {MAX_STRING_BYTES} \
                     UTF8 bytes, but it consists of {} bytes.",
                    t.len()
                ));
            }
        }
        Metadatum::List(xs) => xs.iter().for_each(|x| range_errors(x, errs, first_only)),
        Metadatum::Map(kvs) => kvs.iter().for_each(|(k, v)| {
            range_errors(k, errs, first_only);
            range_errors(v, errs, first_only);
        }),
    }
}

fn number_out_of_range(n: &str) -> String {
    format!("Numeric metadata value {n} is outside the range -(2^64-1) .. 2^64-1.")
}

/// `validateTxMetadata`, as cardano-cli reports it for a CBOR metadata file:
/// every error, one line each, labelled by key.
pub fn validate_tx_metadata(md: &TxMetadata) -> Result<(), String> {
    let mut lines = Vec::new();
    for (label, value) in md {
        let mut errs = Vec::new();
        range_errors(value, &mut errs, false);
        lines.extend(errs.into_iter().map(|e| format!("key {label}:{e}")));
    }
    if lines.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Error validating transaction metadata at: \n{}",
            lines.join("\n")
        ))
    }
}

// ─── JSON (`metadataFromJson`) ─────────────────────────────────────────────

/// A parsed JSON value. Numbers keep their source text, because metadata
/// integers range over `-(2^64-1) .. 2^64-1` and aeson reads numbers as exact
/// decimals. Object keys are sorted and, as with aeson, the first of two
/// duplicate keys wins.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

/// `metadataFromJson`.
pub fn metadata_from_json(schema: JsonSchema, json: &Json) -> Result<TxMetadata, String> {
    let Json::Object(items) = json else {
        return Err(
            "The JSON metadata top level must be a map (JSON object) from word to value.".into(),
        );
    };
    let mut md = TxMetadata::new();
    // aeson's KeyMap is ordered by key text, so items are converted (and the
    // first failure is reported) in key-text order.
    for (key, value) in items {
        let label = top_level_label(key).ok_or_else(|| {
            format!(
                "The JSON metadata top level must be a map (JSON object) with unsigned \
                 integer keys.\nInvalid key: {}",
                haskell_show_str(key.chars())
            )
        })?;
        let converted = match schema {
            JsonSchema::NoSchema => from_json_no_schema(value),
            JsonSchema::Detailed => from_json_detailed(value),
        }
        .map_err(|detail| {
            format!(
                "JSON schema error within the metadata item {label}: {}\n{detail}",
                aeson_encode(value)
            )
        })?;
        let mut errs = Vec::new();
        range_errors(&converted, &mut errs, true);
        if let Some(first) = errs.into_iter().next() {
            return Err(format!(
                "Value out of range within the metadata item {label}: {}\n{first}",
                aeson_encode(value)
            ));
        }
        md.insert(label, converted);
    }
    Ok(md)
}

/// `pUnsigned <* endOfInput`, bounded by `maxBound :: Word64`.
fn top_level_label(key: &str) -> Option<u64> {
    if !is_unsigned_decimal(key) {
        return None;
    }
    key.parse::<u64>().ok()
}

/// `pUnsigned`: one or more digits, with no redundant leading zero.
pub(super) fn is_unsigned_decimal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && !(s.len() > 1 && s.starts_with('0'))
}

/// `metadataValueFromJsonNoSchema`.
fn from_json_no_schema(value: &Json) -> Result<Metadatum, String> {
    match value {
        Json::Null => Err("JSON null values are not supported.".into()),
        Json::Bool(_) => Err("JSON bool values are not supported.".into()),
        Json::Number(lit) => json_integer(lit),
        Json::String(s) => Ok(match s.strip_prefix("0x").and_then(lowercase_hex) {
            Some(bytes) => Metadatum::Bytes(bytes),
            None => Metadatum::Text(s.clone()),
        }),
        Json::Array(xs) => Ok(Metadatum::List(
            xs.iter()
                .map(from_json_no_schema)
                .collect::<Result<_, _>>()?,
        )),
        Json::Object(kvs) => {
            let mut pairs = Vec::with_capacity(kvs.len());
            for (k, v) in kvs {
                pairs.push((no_schema_key(k), from_json_no_schema(v)?));
            }
            Ok(Metadatum::Map(sort_canonical_for_cbor(pairs)))
        }
    }
}

/// `convKey`: a key that parses as a signed decimal (`pSigned`) becomes a
/// number, one that parses as `0x` + lowercase hex (`pBytes`) becomes
/// bytes, anything else text.
fn no_schema_key(k: &str) -> Metadatum {
    let unsigned = k.strip_prefix(['+', '-']).unwrap_or(k);
    if is_unsigned_decimal(unsigned) {
        let negative = k.starts_with('-');
        return integer_from_digits(negative, unsigned.trim_start_matches('0'));
    }
    if let Some(bytes) = k.strip_prefix("0x").and_then(lowercase_hex) {
        return Metadatum::Bytes(bytes);
    }
    Metadatum::Text(k.to_string())
}

/// Base16 with no uppercase `A`-`F`, as both the no-schema value rule and
/// `pBytes` require.
pub(super) fn lowercase_hex(s: &str) -> Option<Vec<u8>> {
    if s.bytes().any(|b| (b'A'..=b'F').contains(&b)) {
        return None;
    }
    hex::decode(s).ok()
}

/// `sortCanonicalForCbor`: order map entries by the encoded key read as a
/// big-endian unsigned integer. A CBOR encoding never starts with a zero
/// byte unless it is the one-byte encoding of 0, so this is shorter first,
/// then bytewise. The sort is stable, so equal keys keep key-text order.
fn sort_canonical_for_cbor(mut pairs: Vec<(Metadatum, Metadatum)>) -> Vec<(Metadatum, Metadatum)> {
    // `sort_by_cached_key` is stable.
    pairs.sort_by_cached_key(|(k, _)| {
        let mut buf = Vec::new();
        encode_metadatum(&mut buf, k);
        (buf.len(), buf)
    });
    pairs
}

/// `metadataValueFromJsonDetailedSchema`.
fn from_json_detailed(value: &Json) -> Result<Metadatum, String> {
    let Json::Object(m) = value else {
        return Err(format!(
            "JSON object expected. Unexpected value: {}",
            aeson_encode(value)
        ));
    };
    if m.len() == 1 {
        let (key, v) = m.iter().next().expect("one entry");
        match (key.as_str(), v) {
            ("int", Json::Number(lit)) => return json_integer(lit),
            ("bytes", Json::String(s)) => {
                if let Ok(bytes) = hex::decode(s) {
                    return Ok(Metadatum::Bytes(bytes));
                }
            }
            ("string", Json::String(s)) => return Ok(Metadatum::Text(s.clone())),
            ("list", Json::Array(xs)) => {
                return Ok(Metadatum::List(
                    xs.iter()
                        .map(from_json_detailed)
                        .collect::<Result<_, _>>()?,
                ));
            }
            ("map", Json::Array(kvs)) => {
                let mut pairs = Vec::with_capacity(kvs.len());
                for kv in kvs {
                    pairs.push(detailed_map_pair(kv)?);
                }
                return Ok(Metadatum::Map(pairs));
            }
            _ => {}
        }
        if ["int", "bytes", "string", "list", "map"].contains(&key.as_str()) {
            return Err(format!(
                "The value in the field {key} does not have the type required by the \
                 schema.\nUnexpected value: {}",
                aeson_encode(v)
            ));
        }
    }
    Err(format!(
        "JSON object does not match the schema.\nExpected a single field named \"int\", \
         \"bytes\", \"string\", \"list\" or \"map\".\nUnexpected object field(s): {}",
        aeson_encode(value)
    ))
}

/// `convKeyValuePair`: an object of exactly the two keys `k` and `v`.
fn detailed_map_pair(kv: &Json) -> Result<(Metadatum, Metadatum), String> {
    if let Json::Object(m) = kv {
        if let (2, Some(k), Some(v)) = (m.len(), m.get("k"), m.get("v")) {
            return Ok((from_json_detailed(k)?, from_json_detailed(v)?));
        }
    }
    Err(format!(
        "Expected a list of key/value pair {{ \"k\": ..., \"v\": ... }} objects.\nUnexpected \
         value: {}",
        aeson_encode(kv)
    ))
}

// ─── JSON numbers ──────────────────────────────────────────────────────────

/// A JSON number literal split into its decimal digits.
pub(super) struct Decimal {
    pub(super) negative: bool,
    /// Significant digits, with no leading or trailing zeros; empty for zero.
    pub(super) digits: String,
    /// The value is `digits * 10^exp10`.
    pub(super) exp10: i64,
    /// aeson's unnormalised exponent: the literal exponent minus the number
    /// of fraction digits.
    raw_exp10: i64,
}

pub(super) fn split_decimal(lit: &str) -> Decimal {
    let negative = lit.starts_with('-');
    let body = lit.trim_start_matches('-');
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], &body[i + 1..]),
        None => (body, "0"),
    };
    // An exponent too large for i64 is far beyond any metadata range; clamp
    // it, keeping its sign, so that the value still classifies correctly.
    let exp: i64 = exp.parse().unwrap_or(if exp.starts_with('-') {
        i64::MIN / 4
    } else {
        i64::MAX / 4
    });
    let (int_part, frac_part) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
        None => (mantissa, ""),
    };
    let raw_exp10 = exp.saturating_sub(frac_part.len() as i64);
    let all = format!("{int_part}{frac_part}");
    let trimmed_left = all.trim_start_matches('0');
    let trimmed = trimmed_left.trim_end_matches('0');
    let exp10 = raw_exp10.saturating_add((trimmed_left.len() - trimmed.len()) as i64);
    Decimal {
        negative,
        digits: trimmed.to_string(),
        exp10,
        raw_exp10,
    }
}

/// `Scientific.floatingOrInteger` followed by `TxMetaNumber`: an integral
/// value (`1.0` and `1e2` included) becomes a number; anything else is
/// `TxMetadataJsonNumberNotInteger`.
fn json_integer(lit: &str) -> Result<Metadatum, String> {
    let d = split_decimal(lit);
    if d.digits.is_empty() {
        return Ok(Metadatum::Int(0));
    }
    if d.exp10 < 0 {
        let value: f64 = lit.parse().unwrap_or(0.0);
        return Err(format!(
            "JSON numbers must be integers. Unexpected value: {}",
            haskell_show_double(value)
        ));
    }
    // More than 20 digits is out of range whatever they are; keep the text
    // for the error message.
    if d.digits.len() as i64 + d.exp10 > 20 {
        return Ok(Metadatum::BigInt {
            negative: d.negative,
            digits: d.digits,
            zeros: d.exp10.clamp(0, MAX_BIG_ZEROS) as u64,
        });
    }
    let mut magnitude = d.digits.clone();
    magnitude.extend(std::iter::repeat_n('0', d.exp10 as usize));
    Ok(integer_from_digits(d.negative, &magnitude))
}

/// Cap on the zeros an out-of-range integer is printed with. cardano-cli
/// prints every digit of, say, `1e999999999`; that takes it unbounded time and
/// memory, so the text is cut off here instead.
const MAX_BIG_ZEROS: i64 = 1 << 20;

fn big_integer_text(d: &Decimal) -> String {
    let zeros = d.exp10.clamp(0, MAX_BIG_ZEROS) as usize;
    let mut s = String::with_capacity(d.digits.len() + zeros + 1);
    if d.negative {
        s.push('-');
    }
    s.push_str(&d.digits);
    s.extend(std::iter::repeat_n('0', zeros));
    s
}

/// An integer from its magnitude digits (no leading zeros; empty means 0).
fn integer_from_digits(negative: bool, magnitude: &str) -> Metadatum {
    if magnitude.is_empty() {
        return Metadatum::Int(0);
    }
    match magnitude.parse::<u128>() {
        Ok(m) if m <= MAX_MAGNITUDE + 1 => {
            let m = m as i128;
            Metadatum::Int(if negative { -m } else { m })
        }
        _ => Metadatum::BigInt {
            negative,
            digits: magnitude.to_string(),
            zeros: 0,
        },
    }
}

// ─── Haskell renderings used in error messages ─────────────────────────────

/// `Aeson.encode` of a parsed value as cardano-cli prints it in an error:
/// compact, keys in order, numbers per aeson's `scientific` encoder. The
/// message uses `pretty (LBS.unpack (Aeson.encode v))`, which reads each
/// UTF-8 byte as one character, so non-ASCII text comes out as the Latin-1
/// reading of its bytes, re-encoded as UTF-8.
pub fn aeson_encode(v: &Json) -> String {
    let mut out = String::new();
    aeson_encode_into(&mut out, v);
    out.bytes().map(char::from).collect()
}

fn aeson_encode_into(out: &mut String, v: &Json) {
    match v {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(lit) => out.push_str(&aeson_number(lit)),
        Json::String(s) => aeson_string(out, s),
        Json::Array(xs) => {
            out.push('[');
            for (i, x) in xs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                aeson_encode_into(out, x);
            }
            out.push(']');
        }
        Json::Object(kvs) => {
            out.push('{');
            for (i, (k, x)) in kvs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                aeson_string(out, k);
                out.push(':');
                aeson_encode_into(out, x);
            }
            out.push('}');
        }
    }
}

/// aeson's number encoder: the integer value when the unnormalised exponent
/// is in `0 ..= 1024`, `formatScientific Generic` otherwise.
fn aeson_number(lit: &str) -> String {
    let d = split_decimal(lit);
    let integral = (0..=1024).contains(&d.raw_exp10);
    if d.digits.is_empty() {
        return if integral { "0" } else { "0.0" }.into();
    }
    if integral {
        return big_integer_text(&d);
    }
    // toDecimalDigits: value = 0.d1d2... * 10^e.
    let e = d.digits.len() as i64 + d.exp10;
    haskell_generic_float(d.negative, &d.digits, e)
}

fn aeson_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Haskell `show :: Double -> String`.
pub(super) fn haskell_show_double(x: f64) -> String {
    // Rust's `{:e}` prints the shortest digits that round-trip, the same
    // digits as Haskell's `floatToDigits`.
    let s = format!("{:e}", x.abs());
    let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i64 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if digits == "0" {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    haskell_generic_float(x.is_sign_negative(), &digits, exp + 1)
}

/// `formatRealFloat FFGeneric Nothing` / `formatScientific Generic Nothing`
/// for `0.digits * 10^e`.
fn haskell_generic_float(negative: bool, digits: &str, e: i64) -> String {
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if !(0..=7).contains(&e) {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() { "0" } else { rest };
        out.push_str(&format!("{first}.{rest}e{}", e - 1));
    } else if e == 0 {
        out.push_str("0.");
        out.push_str(digits);
    } else {
        let e = e as usize;
        if digits.len() > e {
            out.push_str(&digits[..e]);
            out.push('.');
            out.push_str(&digits[e..]);
        } else {
            out.push_str(digits);
            out.extend(std::iter::repeat_n('0', e - digits.len()));
            out.push_str(".0");
        }
    }
    out
}

/// Haskell `show` of a `String` (and, byte by byte, of a `ByteString`).
pub fn haskell_show_str(chars: impl Iterator<Item = char>) -> String {
    const NAMES: [&str; 32] = [
        "NUL", "SOH", "STX", "ETX", "EOT", "ENQ", "ACK", "a", "b", "t", "n", "v", "f", "r", "SO",
        "SI", "DLE", "DC1", "DC2", "DC3", "DC4", "NAK", "SYN", "ETB", "CAN", "EM", "SUB", "ESC",
        "FS", "GS", "RS", "US",
    ];
    let mut out = String::from("\"");
    let mut chars = chars.peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                out.push('\\');
                out.push_str(NAMES[c as usize]);
                // "\SO" followed by 'H' would read back as "\SOH".
                if c == '\x0e' && chars.peek() == Some(&'H') {
                    out.push_str("\\&");
                }
            }
            '\x7f' => out.push_str("\\DEL"),
            c if (c as u32) > 0x7f => {
                out.push_str(&format!("\\{}", c as u32));
                // A numeric escape followed by a digit needs a separator.
                if chars.peek().is_some_and(|n| n.is_ascii_digit()) {
                    out.push_str("\\&");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ─── A strict JSON reader ──────────────────────────────────────────────────

/// Parse a JSON document (RFC 8259). Numbers keep their source text; see
/// [`Json`].
pub fn parse_json(text: &str) -> Result<Json, String> {
    let mut p = JsonParser {
        s: text.as_bytes(),
        pos: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.pos != p.s.len() {
        return Err(format!("unexpected trailing input at byte {}", p.pos));
    }
    Ok(v)
}

struct JsonParser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.s.get(self.pos) {
            self.pos += 1;
        }
    }

    fn err<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at byte {}", self.pos))
    }

    fn eat(&mut self, b: u8) -> bool {
        if self.s.get(self.pos) == Some(&b) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_JSON_DEPTH {
            return self.err("JSON nested too deeply");
        }
        match self.s.get(self.pos) {
            None => self.err("unexpected end of input, expecting a JSON value"),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => {
                for (word, v) in [
                    ("true", Json::Bool(true)),
                    ("false", Json::Bool(false)),
                    ("null", Json::Null),
                ] {
                    if self.s[self.pos..].starts_with(word.as_bytes()) {
                        self.pos += word.len();
                        return Ok(v);
                    }
                }
                self.err("unexpected input, expecting a JSON value")
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1;
        let mut m = BTreeMap::new();
        self.ws();
        if self.eat(b'}') {
            return Ok(Json::Object(m));
        }
        loop {
            self.ws();
            if self.s.get(self.pos) != Some(&b'"') {
                return self.err("expecting an object key");
            }
            let k = self.string()?;
            self.ws();
            if !self.eat(b':') {
                return self.err("expecting ':'");
            }
            self.ws();
            let v = self.value(depth + 1)?;
            // aeson keeps the first of two duplicate keys.
            m.entry(k).or_insert(v);
            self.ws();
            if self.eat(b',') {
                continue;
            }
            if self.eat(b'}') {
                return Ok(Json::Object(m));
            }
            return self.err("expecting ',' or '}'");
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1;
        let mut xs = Vec::new();
        self.ws();
        if self.eat(b']') {
            return Ok(Json::Array(xs));
        }
        loop {
            self.ws();
            xs.push(self.value(depth + 1)?);
            self.ws();
            if self.eat(b',') {
                continue;
            }
            if self.eat(b']') {
                return Ok(Json::Array(xs));
            }
            return self.err("expecting ',' or ']'");
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        self.eat(b'-');
        if self.eat(b'0') {
            if self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return self.err("leading zero in a number");
            }
        } else if self.digits() == 0 {
            return self.err("expecting a digit");
        }
        if self.eat(b'.') && self.digits() == 0 {
            return self.err("expecting a fraction digit");
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if self.digits() == 0 {
                return self.err("expecting an exponent digit");
            }
        }
        let lit = std::str::from_utf8(&self.s[start..self.pos]).expect("ASCII number");
        Ok(Json::Number(lit.to_string()))
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let bad = || format!("bad \\u escape at byte {}", self.pos);
        let h = self.s.get(self.pos..self.pos + 4).ok_or_else(bad)?;
        if !h.iter().all(u8::is_ascii_hexdigit) {
            return Err(bad());
        }
        let v = u32::from_str_radix(std::str::from_utf8(h).expect("hex digits"), 16)
            .map_err(|_| bad())?;
        self.pos += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let start = self.pos;
            while let Some(&b) = self.s.get(self.pos) {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            // The input is a &str and the run stops only at ASCII bytes, so
            // the slice is valid UTF-8.
            out.push_str(std::str::from_utf8(&self.s[start..self.pos]).expect("utf-8 run"));
            match self.s.get(self.pos) {
                None => return self.err("unterminated string"),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let Some(&e) = self.s.get(self.pos) else {
                        return self.err("unterminated string");
                    };
                    self.pos += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let c = if (0xD800..0xDC00).contains(&hi)
                                && self.s[self.pos..].starts_with(b"\\u")
                            {
                                let save = self.pos;
                                self.pos += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))
                                } else {
                                    self.pos = save;
                                    None
                                }
                            } else {
                                char::from_u32(hi)
                            };
                            // aeson refuses the whole document when an
                            // escape leaves a lone surrogate.
                            match c {
                                Some(c) => out.push(c),
                                None => return Err(INVALID_UTF8.to_string()),
                            }
                        }
                        _ => return self.err("invalid escape"),
                    }
                }
                Some(_) => return self.err("control character in string"),
            }
        }
    }
}

// ─── CBOR (`deserialiseFromCBOR AsTxMetadata`) ─────────────────────────────

/// Decode a `--metadata-cbor-file`: `decodeFullDecoder' shelleyProtVer
/// "TxMetadata" decCBOR` at type `Map Word64 Metadatum`, with cborg's error
/// texts. Encoding need not be canonical: indefinite lengths and wide heads
/// are accepted, and a repeated label keeps its last value. String lengths
/// are not checked here; at the Shelley version `decodeMetadatum` leaves that
/// to `validateTxMetadata`.
pub fn metadata_from_cbor(bytes: &[u8]) -> Result<TxMetadata, String> {
    let mut d = CborReader { s: bytes, pos: 0 };
    let md = d.top().map_err(|(pos, msg)| {
        format!(
            "DecoderErrorDeserialiseFailure \"TxMetadata\" (DeserialiseFailure {pos} {})",
            haskell_show_str(msg.chars())
        )
    })?;
    if d.pos < bytes.len() {
        return Err(format!(
            "DecoderErrorLeftover \"TxMetadata\" {}",
            haskell_show_str(bytes[d.pos..].iter().map(|b| *b as char))
        ));
    }
    Ok(md)
}

type CborErr = (usize, String);

struct CborReader<'a> {
    s: &'a [u8],
    pos: usize,
}

/// A decoded CBOR head.
struct Head {
    major: u8,
    /// The argument; `None` for an indefinite length.
    arg: Option<u64>,
}

impl CborReader<'_> {
    fn eof(&self) -> CborErr {
        (self.s.len(), "end of input".into())
    }

    /// cborg's `TokenType` name for the token at `at`.
    fn token_type(&self, at: usize) -> &'static str {
        let b = self.s[at];
        match (b >> 5, b & 0x1f) {
            (_, 28..=30) | (0 | 1 | 6, 31) => "TypeInvalid",
            (0, 27) => "TypeUInt64",
            (0, _) => "TypeUInt",
            (1, 27) => "TypeNInt64",
            (1, _) => "TypeNInt",
            (2, 31) => "TypeBytesIndef",
            (2, _) => "TypeBytes",
            (3, 31) => "TypeStringIndef",
            (3, _) => "TypeString",
            (4, 31) => "TypeListLenIndef",
            (4, 27) => "TypeListLen64",
            (4, _) => "TypeListLen",
            (5, 31) => "TypeMapLenIndef",
            (5, 27) => "TypeMapLen64",
            (5, _) => "TypeMapLen",
            (6, 2 | 3) => "TypeInteger",
            (6, 27) => "TypeTag64",
            (6, _) => "TypeTag",
            (7, 20 | 21) => "TypeBool",
            (7, 22) => "TypeNull",
            (7, 25) => "TypeFloat16",
            (7, 26) => "TypeFloat32",
            (7, 27) => "TypeFloat64",
            (7, 31) => "TypeBreak",
            _ => "TypeSimple",
        }
    }

    fn head(&mut self) -> Result<Head, CborErr> {
        let &b = self.s.get(self.pos).ok_or_else(|| self.eof())?;
        let (major, info) = (b >> 5, b & 0x1f);
        let width = match info {
            0..=23 => 0,
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => {
                self.pos += 1;
                return Ok(Head { major, arg: None });
            }
        };
        let body = self
            .s
            .get(self.pos + 1..self.pos + 1 + width)
            .ok_or_else(|| self.eof())?;
        let arg = if width == 0 {
            info as u64
        } else {
            body.iter().fold(0u64, |a, b| (a << 8) | *b as u64)
        };
        self.pos += 1 + width;
        Ok(Head {
            major,
            arg: Some(arg),
        })
    }

    /// One more element of a container: `remaining` counts down a definite
    /// length; an indefinite one (`None`) ends at a break byte.
    fn more(&mut self, remaining: &mut Option<u64>) -> Result<bool, CborErr> {
        match remaining {
            Some(0) => Ok(false),
            Some(n) => {
                *n -= 1;
                Ok(true)
            }
            None => match self.s.get(self.pos) {
                None => Err(self.eof()),
                Some(0xff) => {
                    self.pos += 1;
                    Ok(false)
                }
                Some(_) => Ok(true),
            },
        }
    }

    fn top(&mut self) -> Result<TxMetadata, CborErr> {
        let start = self.pos;
        let first = *self.s.get(start).ok_or_else(|| self.eof())?;
        if first >> 5 != 5 || matches!(first & 0x1f, 28..=30) {
            return Err((start, "expected map len or indef".into()));
        }
        let mut remaining = self.head()?.arg;
        let mut md = TxMetadata::new();
        while self.more(&mut remaining)? {
            let at = self.pos;
            let label = match self.s.get(at).map(|b| (b >> 5, b & 0x1f)) {
                None => return Err(self.eof()),
                Some((0, 0..=27)) => self.head()?.arg.expect("definite uint"),
                Some(_) => return Err((at, "expected word".into())),
            };
            let value = self.metadatum(0)?;
            // `Map.fromList`: the last occurrence of a label wins.
            md.insert(label, value);
        }
        Ok(md)
    }

    fn unsupported(&self, at: usize) -> CborErr {
        (
            at,
            format!(
                "An error occured while decoding metadata.\nError: Unsupported token type {}",
                self.token_type(at)
            ),
        )
    }

    /// The payload of a byte or text string, joining indefinite chunks.
    fn string_payload(&mut self, major: u8, len: Option<u64>) -> Result<Vec<u8>, CborErr> {
        if let Some(len) = len {
            let end = usize::try_from(len)
                .ok()
                .and_then(|l| self.pos.checked_add(l))
                .filter(|e| *e <= self.s.len())
                .ok_or_else(|| self.eof())?;
            let v = self.s[self.pos..end].to_vec();
            self.pos = end;
            return Ok(v);
        }
        let mut out = Vec::new();
        let mut remaining = None;
        while self.more(&mut remaining)? {
            let at = self.pos;
            let h = self.head()?;
            match (h.major == major, h.arg) {
                (true, Some(n)) => {
                    let chunk = self.string_payload(major, Some(n))?;
                    // cborg decodes each chunk of an indefinite text string
                    // on its own, so a character split across two chunks is
                    // invalid even when the joined bytes are not.
                    if major == 3 && std::str::from_utf8(&chunk).is_err() {
                        return Err((at, "invalid UTF8".into()));
                    }
                    out.extend(chunk)
                }
                _ => {
                    let what = if major == 2 {
                        "expected bytes"
                    } else {
                        "expected string"
                    };
                    return Err((at, what.into()));
                }
            }
        }
        Ok(out)
    }

    fn metadatum(&mut self, depth: usize) -> Result<Metadatum, CborErr> {
        let at = self.pos;
        let &b = self.s.get(at).ok_or_else(|| self.eof())?;
        if depth >= MAX_DEPTH {
            return Err((at, "metadata nested too deeply".into()));
        }
        let (major, info) = (b >> 5, b & 0x1f);
        if matches!(info, 28..=30) || (info == 31 && matches!(major, 0 | 1 | 6 | 7)) {
            return Err(self.unsupported(at));
        }
        match major {
            0 | 1 => {
                let v = self.head()?.arg.expect("definite integer") as i128;
                Ok(Metadatum::Int(if major == 0 { v } else { -1 - v }))
            }
            2 | 3 => {
                let len = self.head()?.arg;
                let bytes = self.string_payload(major, len)?;
                if major == 2 {
                    Ok(Metadatum::Bytes(bytes))
                } else {
                    String::from_utf8(bytes)
                        .map(Metadatum::Text)
                        .map_err(|_| (at, "invalid UTF8".into()))
                }
            }
            4 => {
                let mut remaining = self.head()?.arg;
                let mut xs = Vec::new();
                while self.more(&mut remaining)? {
                    xs.push(self.metadatum(depth + 1)?);
                }
                Ok(Metadatum::List(xs))
            }
            5 => {
                let mut remaining = self.head()?.arg;
                let mut kvs = Vec::new();
                while self.more(&mut remaining)? {
                    let k = self.metadatum(depth + 1)?;
                    let v = self.metadatum(depth + 1)?;
                    kvs.push((k, v));
                }
                Ok(Metadatum::Map(kvs))
            }
            _ => Err(self.unsupported(at)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aux_hex(schema: JsonSchema, json: &str) -> String {
        let md = metadata_from_json(schema, &parse_json(json).unwrap()).unwrap();
        hex::encode(auxiliary_data_cbor(&md).unwrap())
    }

    /// The labels sit at the top level of the metadata map, inside the
    /// Alonzo `#6.259({0: ...})` wrapper; they are not nested under label 0.
    /// Expected bytes from cardano-cli 11.7.0.0 `conway transaction build-raw`.
    #[test]
    fn labels_are_top_level_not_nested_under_label_zero() {
        assert_eq!(
            aux_hex(
                JsonSchema::NoSchema,
                r#"{"674": {"msg": ["Hello, Cardano!"]}}"#
            ),
            "d90103a100a11902a2a1636d7367816f48656c6c6f2c2043617264616e6f21"
        );
    }

    /// A build without metadata files must not start the big-stack worker.
    #[test]
    fn no_metadata_files_start_no_worker() {
        let before = WORKER_SPAWNS.with(|n| n.get());
        assert!(build_auxiliary_data(JsonSchema::NoSchema, &[])
            .unwrap()
            .is_none());
        assert_eq!(WORKER_SPAWNS.with(|n| n.get()), before);
    }

    /// The counter does see a spawn, so the test above can fail.
    #[test]
    fn metadata_files_start_the_worker() {
        let dir = std::env::temp_dir().join(format!("tx-metadata-spawn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("m.json");
        std::fs::write(&f, r#"{"1": 1}"#).unwrap();
        let before = WORKER_SPAWNS.with(|n| n.get());
        let arg = parse_metadata_json_file_arg(f.to_str().unwrap()).unwrap();
        assert!(build_auxiliary_data(JsonSchema::NoSchema, &[arg])
            .unwrap()
            .is_some());
        assert_eq!(WORKER_SPAWNS.with(|n| n.get()), before + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_metadata_produces_no_auxiliary_data() {
        let md = metadata_from_json(JsonSchema::NoSchema, &parse_json("{}").unwrap()).unwrap();
        assert!(auxiliary_data_cbor(&md).is_none());
    }

    #[test]
    fn json_integers_follow_scientific_floating_or_integer() {
        assert_eq!(json_integer("1.0"), Ok(Metadatum::Int(1)));
        assert_eq!(json_integer("1e2"), Ok(Metadatum::Int(100)));
        assert_eq!(json_integer("2.5e1"), Ok(Metadatum::Int(25)));
        assert_eq!(json_integer("-0"), Ok(Metadatum::Int(0)));
        assert_eq!(
            json_integer("-18446744073709551615"),
            Ok(Metadatum::Int(-(u64::MAX as i128)))
        );
        assert_eq!(
            json_integer("18446744073709551616"),
            Ok(Metadatum::Int(1 << 64))
        );
        assert_eq!(
            json_integer("1.5"),
            Err("JSON numbers must be integers. Unexpected value: 1.5".into())
        );
    }

    #[test]
    fn haskell_double_rendering() {
        assert_eq!(haskell_show_double(1.5), "1.5");
        assert_eq!(haskell_show_double(0.5), "0.5");
        assert_eq!(haskell_show_double(0.05), "5.0e-2");
        assert_eq!(haskell_show_double(-2.25), "-2.25");
        assert_eq!(haskell_show_double(12345678.5), "1.23456785e7");
        assert_eq!(haskell_show_double(1234567.5), "1234567.5");
    }

    #[test]
    fn aeson_number_rendering() {
        assert_eq!(aeson_number("1.0"), "1.0");
        assert_eq!(aeson_number("2.5e1"), "25");
        assert_eq!(aeson_number("-0"), "0");
        assert_eq!(aeson_number("0.0"), "0.0");
        assert_eq!(aeson_number("1.5"), "1.5");
    }

    #[test]
    fn haskell_string_show() {
        assert_eq!(haskell_show_str("abc".chars()), "\"abc\"");
        assert_eq!(haskell_show_str("\u{1}A\n".chars()), "\"\\SOHA\\n\"");
        assert_eq!(haskell_show_str("\u{e9}1".chars()), "\"\\233\\&1\"");
        assert_eq!(haskell_show_str("\u{e}H".chars()), "\"\\SO\\&H\"");
    }

    #[test]
    fn duplicate_json_keys_keep_the_first() {
        assert_eq!(
            parse_json(r#"{"1": 1, "1": 2}"#).unwrap(),
            Json::Object(BTreeMap::from([(
                "1".to_string(),
                Json::Number("1".into())
            )]))
        );
    }

    #[test]
    fn json_parser_rejects_malformed_documents() {
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\" 1}",
            "01",
            "1.",
            "-",
            "\"\u{1}\"",
            "nul",
            "{} x",
            "\"\\u12\"",
        ] {
            assert!(parse_json(bad).is_err(), "{bad:?} accepted");
        }
    }
}
