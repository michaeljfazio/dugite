//! CBOR reader wrapping `minicbor::Decoder` with offset tracking.
//!
//! [`Reader`] is the primary interface for all in-house CBOR decoders. It adds:
//!
//! - **Offset tracking** via [`Reader::position`] and [`Reader::slice_from`], which
//!   allow [`crate::decode::raw::KeepRaw`] to take zero-copy slices of the original buffer.
//! - **CBOR tag helpers** for the tag types Cardano uses: tag 2/3 bignums, tag 24
//!   embedded CBOR, tag 30 rationals, and tag 258 sets.
//! - **`read_set`** that transparently handles both tagged (Conway+) and untagged
//!   (pre-Conway) set encoding.
//! - **`read_indef_bytes`** that concatenates indefinite-length byte string chunks
//!   in wire order — critical for Plutus data where the exact chunk boundaries
//!   affect the `script_data_hash`.
//!
//! The underlying byte-exact CBOR skip primitive
//! (`crate::haskell_snapshot::cbor_utils::skip_cbor_value`) is reused here so that
//! the `skip` method is validated against the Haskell node's encoder.

use crate::error::SerializationError;
use crate::haskell_snapshot::cbor_utils::skip_cbor_value;
use dugite_primitives::transaction::Rational;
use minicbor::data::Type;
use minicbor::Decoder;
use num_bigint::BigInt;

/// CBOR tag for a finite rational number as defined in RFC 8949 §3.4.
/// Encoding: `tag(30) [numerator, denominator]`.
const TAG_RATIONAL: u64 = 30;

/// The most Euclid steps a ratio whose REDUCED form fits `Word64` can need.
///
/// Euclid's algorithm on `(g*p, g*q)` has exactly the quotient sequence of `(p, q)`: every
/// remainder is `g` times the corresponding remainder of the reduced pair, and the loop ends
/// when the remainder is zero, after the same number of steps. For a reduced pair with
/// `max(p, q) < 2^64` Lame's theorem bounds that count: `k` steps need `max(p, q) >= F(k+1)`,
/// and `F(93) = 12200160415121876738 < 2^64 < F(94)`, so at most 93 steps. `128` leaves ample
/// room. A pair that has not finished within it has a reduced form that does NOT fit `Word64`,
/// which `boundRational` refuses anyway, so the cap refuses nothing Haskell accepts and bounds
/// the work on attacker-sized bignums at 128 big remainders instead of one per quotient of a
/// Fibonacci-like pair (quadratic).
const MAX_WORD64_EUCLID_STEPS: usize = 128;

/// The work of [`bounded_gcd`]'s big remainders, counted in this crate's own unit tests only
/// (`cfg(test)`): the bit length of each dividend, on the calling thread. A normal build sees an
/// empty `#[inline(always)]` function. It is not behind a cargo feature on purpose: feature
/// unification would let a counting build reach the node binary.
#[cfg(not(test))]
#[inline(always)]
fn count_remainder_work(_dividend_bits: u64) {}

#[cfg(test)]
thread_local! {
    static REMAINDER_WORK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_remainder_work(dividend_bits: u64) {
    REMAINDER_WORK.with(|w| w.set(w.get() + dividend_bits));
}

/// Euclid on the MAGNITUDES of `a` and `b`, at most `limit` remainder steps. Returns the gcd and
/// the step count, or `None` when more than `limit` steps are needed. `b != 0`.
fn bounded_gcd(a: &BigInt, b: &BigInt, limit: usize) -> Option<(BigInt, usize)> {
    use num_traits::{ToPrimitive, Zero};
    let (a, b) = (a.magnitude(), b.magnitude());
    let mut steps = 0usize;
    if let (Some(x), Some(y)) = (a.to_u128(), b.to_u128()) {
        let (mut x, mut y) = (x, y);
        while y != 0 {
            if steps == limit {
                return None;
            }
            (x, y) = (y, x % y);
            steps += 1;
        }
        return Some((BigInt::from(x), steps));
    }
    let (mut a, mut b) = (a.clone(), b.clone());
    while !b.is_zero() {
        if steps == limit {
            return None;
        }
        count_remainder_work(a.bits());
        let t = &a % &b;
        a = b;
        b = t;
        steps += 1;
    }
    Some((BigInt::from(a), steps))
}

/// CBOR tag 2: positive bignum (big-endian byte string).
const TAG_BIGNUM_POS: u64 = 2;

/// CBOR tag 3: negative bignum (big-endian byte string; value = -1 - n).
const TAG_BIGNUM_NEG: u64 = 3;

/// CBOR tag 24: embedded CBOR (byte string containing a CBOR value).
pub const TAG_EMBEDDED_CBOR: u64 = 24;

/// CBOR tag 258: mathematical finite set.
///
/// Conway-era CDDL uses `set<a> = #6.258([* a])`. Pre-Conway eras use plain
/// arrays and refuse the tag; [`Reader::read_set`] accepts it from decoder
/// version [`SET_TAG_VERSION`] only.
const TAG_SET: u64 = 258;

/// Tag 258 in its minimal head, `0xd9 0x01 0x02` (major 6, info 25, value 258).
///
/// It is NOT the only form the reference accepts: cborg's `decodeTag` / `decodeTag64`
/// read the tag value from any head width (`da 00000102`, `db 0000000000000102`), so the
/// set readers compare the decoded VALUE, never these bytes. Kept for the tests.
#[cfg(test)]
const TAG_258_HEADER: [u8; 3] = [0xd9, 0x01, 0x02];

/// A CBOR reader wrapping [`minicbor::Decoder`] with offset-tracking capability.
///
/// All public methods return [`crate::error::SerializationError`] on failure.
/// Methods that read structured types (arrays, maps, sets) advance the internal
/// position past the entire structure including all nested values.
///
/// # Offset tracking
///
/// [`Reader::position`] returns the number of bytes consumed from the start of
/// `origin`. [`Reader::slice_from`] takes a snapshot position and returns the
/// slice `origin[start..current_position]`, enabling zero-copy raw-byte
/// extraction for hashing (tx body, witness set, etc.).
pub struct Reader<'b> {
    /// Underlying minicbor decoder.
    inner: Decoder<'b>,
    /// The original input buffer; kept to allow zero-copy byte slicing.
    origin: &'b [u8],
    /// The Haskell decoder version this run decodes at (`getDecoderVersion`).
    ///
    /// Three consumers read it:
    /// - [`Reader::read_recd_header`]: from version [`RECD_FIELD_READING_VERSION`] the `RecD`
    ///   record types switch to a field-reading `decodeRecordNamed`.
    /// - [`Reader::read_decode_map`]: a repeated map key is refused from version 9 and keeps
    ///   the last value below it.
    /// - `header_fields::read_header_bytes`: an indefinite byte string is accepted only from
    ///   version 12.
    ///
    /// The default ([`PRE_DIJKSTRA_DECODER_VERSION`], 9) is Conway's; pre-Conway data MUST be
    /// read through [`Reader::for_era`], and Dijkstra through its own entry point
    /// ([`Reader::with_decoder_version`]).
    decoder_version: u8,
    /// Decode addresses the way `fromCborBackwardsBothAddr` does whatever the decoder
    /// version ([`Reader::with_lenient_addresses`]).
    lenient_addresses: bool,
}

/// The decoder version from which `ifDecoderVersionAtLeast (natVersion @12)` selects the
/// field-reading `decodeRecordNamed` over `RecD` (Dijkstra, `eraProtVerLow = 12`).
pub const RECD_FIELD_READING_VERSION: u8 = 12;

/// The Haskell decoder version an era's blocks and transactions decode at (`eraProtVerLow`).
pub fn decoder_version_for_era(era: dugite_primitives::era::Era) -> u8 {
    use dugite_primitives::era::Era;
    match era {
        Era::Byron => 0,
        Era::Shelley => 2,
        Era::Allegra => 3,
        Era::Mary => 4,
        Era::Alonzo => 5,
        Era::Babbage => 7,
        Era::Conway => 9,
        Era::Dijkstra => 12,
    }
}

/// The decoder version [`Reader::new`] starts at: Conway's `eraProtVerLow`, the last
/// version below [`RECD_FIELD_READING_VERSION`] any dugite era decodes at.
pub const PRE_DIJKSTRA_DECODER_VERSION: u8 = 9;

/// The decoder version from which a set may be written behind tag 258 (`decodeSet`'s
/// `ifDecoderVersionAtLeast (natVersion @9)`, Conway's `eraProtVerLow`).
pub const SET_TAG_VERSION: u8 = 9;

impl<'b> Reader<'b> {
    /// Create a new `Reader` backed by the given byte slice.
    ///
    /// The slice is passed to `minicbor::Decoder` and also retained as `origin`
    /// for zero-copy slicing via [`Reader::slice_from`].
    pub fn new(buf: &'b [u8]) -> Self {
        Self {
            inner: Decoder::new(buf),
            origin: buf,
            decoder_version: PRE_DIJKSTRA_DECODER_VERSION,
            lenient_addresses: false,
        }
    }

    /// A reader that decodes at `era`'s Haskell decoder version (`eraProtVerLow`).
    pub fn for_era(buf: &'b [u8], era: dugite_primitives::era::Era) -> Self {
        Self::new(buf).with_decoder_version(decoder_version_for_era(era))
    }

    /// Decode at the given Haskell decoder version (see the `decoder_version` field).
    #[must_use]
    pub fn with_decoder_version(mut self, version: u8) -> Self {
        self.decoder_version = version;
        self
    }

    /// Read addresses with the pre-Babbage tolerance for bytes after the address, whatever
    /// the decoder version. For re-decoding an output the ledger already accepted (a stored
    /// or resolved UTxO), where the era it was created in is not the era the reader is told.
    #[must_use]
    pub fn with_lenient_addresses(mut self) -> Self {
        self.lenient_addresses = true;
        self
    }

    /// First decoder version that refuses bytes after an address: Babbage's `eraProtVerLow`.
    pub const RIGOROUS_ADDRESS_VERSION: u8 = 7;

    /// Decode the byte string of an `Addr` field at this reader's decoder version.
    ///
    /// cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs` `fromCborBothAddr`
    /// (L455-470): `ifDecoderVersionAtLeast (natVersion @7)` selects
    /// `fromCborRigorousBothAddr` (L479-488, `isLenient = False`, so `ensureBufIsConsumed`
    /// runs: "Left over bytes"), below it `fromCborBackwardsBothAddr` (L495-503, `isLenient
    /// = True`, the garbage is dropped).
    pub fn decode_address(
        &self,
        bytes: &[u8],
    ) -> Result<dugite_primitives::address::Address, dugite_primitives::address::AddressError> {
        use dugite_primitives::address::{Address, AddressError};
        let addr = if self.lenient_addresses {
            Address::from_bytes(bytes)?
        } else {
            Address::from_bytes_at_decoder_version(bytes, self.decoder_version)?
        };
        // `decodeAddrStateLenientT` (`Address.hs` L655-663) refuses any non-Byron header with
        // `header .&. headerNonShelleyBits /= 0` (`0x8E`), in the lenient and the rigorous form
        // alike, so a reward-account header (`0xE_` / `0xF_`, bit 7 set) is never an `Addr`.
        // `Address::from_bytes` also reads reward accounts (withdrawals, certificates), so the
        // refusal belongs to the output-address decode.
        if matches!(addr, Address::Reward(_)) {
            return Err(AddressError::RewardHeaderNotAnOutputAddress(bytes[0]));
        }
        Ok(addr)
    }

    /// Read a reward account (`AccountAddress`): the 29 bytes `header ‖ 28-byte credential`.
    ///
    /// cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs` `fromCborAccountAddress`
    /// (L913-916) reads the byte string and `decodeAccountAddressT` (L938-955) requires
    /// `header .&. 0b11101110 == 0b11100000` (`0xE0`/`0xE1`/`0xF0`/`0xF1`, "Invalid header for the
    /// account address"), a 28-byte credential, and `ensureBufIsConsumed "AccountAddress"` (no
    /// byte after it). No decoder version gates any of it. Withdrawals, direct deposits, a pool's
    /// reward account, a proposal's return account and a treasury withdrawal's key are all this
    /// type, so a malformed one is a decode failure, not a key the ledger later looks up by its
    /// first 29 bytes.
    pub fn read_reward_account(&mut self) -> Result<Vec<u8>, SerializationError> {
        let bytes = self.read_bytes_vec()?;
        if bytes.len() != 29 || bytes[0] & 0b1110_1110 != 0b1110_0000 {
            return Err(SerializationError::InvalidData(format!(
                "AccountAddress: invalid reward account (length {}, header {:#04x})",
                bytes.len(),
                bytes.first().copied().unwrap_or(0)
            )));
        }
        Ok(bytes)
    }

    /// The Haskell decoder version this reader decodes at.
    #[inline]
    pub fn decoder_version(&self) -> u8 {
        self.decoder_version
    }

    /// Return the current byte offset from the start of the input.
    #[inline]
    pub fn position(&self) -> usize {
        self.inner.position()
    }

    /// Number of input bytes not yet consumed. Every CBOR item is at least one
    /// byte, so a declared element count above this is a lie; use it to bound
    /// up-front allocations sized from an untrusted header.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.origin.len().saturating_sub(self.inner.position())
    }

    /// Return the original input slice from `start` to the current position.
    ///
    /// Used by [`crate::decode::raw::KeepRaw::parse_with`] to capture the raw bytes
    /// of a CBOR value without copying them during decode.
    ///
    /// # Panics (debug only)
    /// Panics in debug builds if `start > self.position()`.
    #[inline]
    pub fn slice_from(&self, start: usize) -> &'b [u8] {
        debug_assert!(
            start <= self.inner.position(),
            "slice_from: start={start} > position={}",
            self.inner.position()
        );
        &self.origin[start..self.inner.position()]
    }

    /// Require that the whole input has been consumed.
    ///
    /// This is `cardano-ledger-binary`'s `decodeFullDecoder` check
    /// (`Cardano.Ledger.Binary.Decoding.Decoding`):
    ///
    /// ```haskell
    /// Right (x, leftover) ->
    ///   if BS.null leftover then pure x
    ///   else Left $ DecoderErrorLeftover lbl leftover
    /// ```
    ///
    /// Haskell applies it to every CBOR-in-CBOR (`#6.24(bytes)`) payload that the ledger
    /// decodes: `decodeBinaryData` (inline datums) and `decodeCIC` -> `decodeFullAnnotator`
    /// (script references). A trailing byte, a stray break or a second value after the
    /// embedded item fails the whole decode.
    pub fn expect_end(&self, what: &str) -> Result<(), SerializationError> {
        let pos = self.inner.position();
        if pos == self.origin.len() {
            Ok(())
        } else {
            Err(SerializationError::CborDecode(format!(
                "{what}: {} trailing byte(s) after the embedded CBOR item \
                 (decodeFullDecoder: DecoderErrorLeftover)",
                self.origin.len() - pos
            )))
        }
    }

    /// Require that a TOP-LEVEL item (a block, a header, a transaction) consumed the whole
    /// input: [`Self::expect_end`] for the item Haskell decodes with `decodeFull*` from an
    /// exact byte string, reported as [`SerializationError::Leftover`] so a caller can tell
    /// a leftover from any other decode failure.
    pub fn expect_full(&self, what: &str) -> Result<(), SerializationError> {
        let pos = self.inner.position();
        if pos == self.origin.len() {
            Ok(())
        } else {
            Err(SerializationError::Leftover {
                what: what.to_string(),
                bytes: self.origin.len() - pos,
            })
        }
    }

    /// Peek at the CBOR major type at the current position without advancing.
    ///
    /// Returns an error if the buffer is exhausted.
    #[inline]
    pub fn peek_major(&self) -> Result<Type, SerializationError> {
        self.inner
            .datatype()
            .map_err(|e| SerializationError::CborDecode(format!("peek_major: {e}")))
    }

    /// Peek at the raw header byte at the current position without advancing.
    ///
    /// Returns `None` if the buffer is exhausted. Used to distinguish a
    /// minimal-width CBOR tag header (single byte, value inlined in the low
    /// 5 bits) from a wider, non-minimal encoding of the same tag value —
    /// `cborg`'s `peekTokenType` (which upstream `cardano-ledger`'s
    /// `PlutusData` decoder is built on) only recognizes the 1-byte inline
    /// form of tags 2/3 as the bignum path (`TypeInteger`); any wider
    /// encoding (e.g. `d8 02`) is routed to `TypeTag` → `decodeConstr`,
    /// which rejects it. See #831.
    #[inline]
    pub fn peek_byte(&self) -> Option<u8> {
        self.origin.get(self.inner.position()).copied()
    }

    /// Consume exactly one CBOR break byte (`0xff`) at the current position.
    ///
    /// Errors if the current value is not a break. This mirrors the upstream
    /// cardano-ledger `decodeBreakOr`/`unless isBreak $ cborError ... "Excess
    /// terms in array"` check that closes an indefinite-length list once its
    /// fixed body has been decoded (`decodeListLikeT`). Used to consume the
    /// trailing break of an indefinite-length structural array whose entries are
    /// read by position rather than via [`read_array`].
    pub fn expect_break(&mut self) -> Result<(), SerializationError> {
        match self.peek_major()? {
            Type::Break => {
                let pos = self.inner.position();
                self.inner.set_position(pos + 1);
                Ok(())
            }
            other => Err(SerializationError::CborDecode(format!(
                "expected CBOR break (0xff) to close indefinite-length array, found {other:?} \
                 (upstream `decodeListLikeT`: \"Excess terms in array\")"
            ))),
        }
    }

    /// Open a fixed-arity record: a definite array of exactly `n` elements, or
    /// an indefinite-length array that [`close_record`](Self::close_record)
    /// later closes with its break. Returns `true` when the array is
    /// indefinite.
    ///
    /// This is `cardano-ledger-binary`'s `decodeRecordNamed name (const n)`
    /// (`Cardano.Ledger.Binary.Decoding.Decoder`, `decodeListLikeT`):
    ///
    /// ```haskell
    /// lenOrIndef <- lift decodeListLenOrIndef
    /// result <- decoder
    /// case lenOrIndef of
    ///   Just n -> actOnLength result n          -- matchSize: exact arity
    ///   Nothing -> lift $ do
    ///     isBreak <- decodeBreakOr
    ///     unless isBreak $ cborError $ DecoderErrorCustom name "Excess terms in array"
    /// ```
    ///
    /// `Summands`/`decodeRecordSum`, `CBORGroup` and the hand-written `decodeRecordNamed` records
    /// go through it, so every fixed-shape record built from them accepts both array forms
    /// (`RecD` does NOT: see [`read_recd_header`](Self::read_recd_header)). An
    /// indefinite array with FEWER than `n` elements fails inside the field
    /// decoders (the break byte is not a valid field); one with MORE fails in
    /// `close_record`. Records Haskell decodes with an explicit
    /// `decodeListLenOf`/`enforceSize` (VRF certs, the redeemer map value) are
    /// definite-only and must NOT use this.
    pub fn read_record_header(&mut self, name: &str, n: u64) -> Result<bool, SerializationError> {
        match self.read_array_header()? {
            Some(len) if len == n => Ok(false),
            None => Ok(true),
            Some(len) => Err(SerializationError::CborDecode(format!(
                "{name}: expected array({n}), got array({len})"
            ))),
        }
    }

    /// Open a fixed-arity array that Haskell decodes with a DEFINITE size check below decoder
    /// version 12 and as a field-reading record from 12 (`cardano-ledger-binary`):
    ///
    /// ```haskell
    /// -- Decoding/DecCBOR.hs: every `DecCBOR (a, b)` / `(a, b, c)` instance
    /// decodeTuple n body =
    ///   ifDecoderVersionAtLeast
    ///     (natVersion @12)
    ///     (decodeRecordNamed "Tuple" (const n) body)
    ///     (decodeListLenOf n *> body)
    ///
    /// -- Decoding/DecCBOR.hs: `DecCBOR (CertifiedVRF v a)`
    /// (ifDecoderVersionAtLeast $ natVersion @12)
    ///   (decodeRecordNamed "CertifiedVRF" (const 2) ..)
    ///   (CertifiedVRF <$ enforceSize "CertifiedVRF" 2 <*> ..)
    /// ```
    ///
    /// Below version 12 the array must be definite with exactly `n` elements (`decodeListLenOf`
    /// and `enforceSize` both refuse an indefinite head); from 12 it behaves like
    /// [`read_record_header`](Self::read_record_header) and also takes `9f <n fields> ff`.
    /// Returns `true` when the array is indefinite, so the caller closes it with
    /// [`close_record`](Self::close_record).
    pub fn read_v12_record_header(
        &mut self,
        name: &str,
        n: u64,
    ) -> Result<bool, SerializationError> {
        if self.decoder_version >= RECD_FIELD_READING_VERSION {
            return self.read_record_header(name, n);
        }
        match self.read_array_header()? {
            Some(len) if len == n => Ok(false),
            other => Err(SerializationError::CborDecode(format!(
                "{name}: expected array({n}), got {other:?}"
            ))),
        }
    }

    /// Open a fixed-arity record that Haskell decodes with `RecD`. Returns `true` when the
    /// array is indefinite AND its break is still owed after the fields, so the caller
    /// closes it with [`close_record`](Self::close_record) exactly as for
    /// [`read_record_header`](Self::read_record_header).
    ///
    /// `Coders.hs`:
    ///
    /// ```haskell
    /// decodeCount (RecD cn) n = decodeRecordNamed "RecD" (const n) (pure (n, cn))
    /// ```
    ///
    /// and `Decoder.hs` (`decodeListLikeT`):
    ///
    /// ```haskell
    /// lenOrIndef <- lift decodeListLenOrIndef
    /// result <- decoder                         -- `pure (n, cn)`: reads NOTHING
    /// case lenOrIndef of
    ///   Just n  -> actOnLength result n         -- matchSize: exact arity
    ///   Nothing -> lift $ do
    ///     isBreak <- decodeBreakOr              -- the break, right after the head
    ///     unless isBreak $ cborError $ DecoderErrorCustom name "Excess terms in array"
    /// ```
    ///
    /// The fields are decoded afterwards by `ApplyD`, outside the array. Below decoder version
    /// 12 an indefinite `RecD` record is therefore the head `9f`, an IMMEDIATE break, and then
    /// the fields as plain siblings: `9f ff <f1> <f2>` decodes and `9f <f1> <f2> ff` does not.
    /// That is the one case where a structural walk (`[]` followed by stray items) and the
    /// typed decode disagree about where the record ends, which is why every span that
    /// crosses one of these records is measured by the typed decoder.
    ///
    /// From [`RECD_FIELD_READING_VERSION`] the same types decode through
    /// `ifDecoderVersionAtLeast (natVersion @12) <field-reading decodeRecordNamed> (RecD ..)`
    /// (e.g. `ExUnits.hs`), so the record behaves like
    /// [`read_record_header`](Self::read_record_header): `9f <fields> ff` decodes and
    /// `9f ff <fields>` does not.
    ///
    /// Types: the Mary value pair, `ExUnits`, `Prices`, `GovActionId`, `VotingProcedure`,
    /// `ProposalProcedure`, `Constitution`, `Anchor` and the Praos `HeaderRaw` (cardano-protocol
    /// 0.2.0.2, node 11.2.3), all version-gated at 12, and the pre-Conway `Update` and
    /// `ShelleyTx` (`RecD` at every version). The Praos `HeaderBody` is NOT `RecD`: it is a
    /// field-reading `decodeRecordNamed` at every version.
    pub fn read_recd_header(&mut self, name: &str, n: u64) -> Result<bool, SerializationError> {
        self.read_recd_header_at(name, n, self.decoder_version)
    }

    /// [`read_recd_header`](Self::read_recd_header) for a `RecD` Haskell does NOT version-gate:
    /// the immediate-break form applies at every decoder version.
    pub fn read_ungated_recd_header(
        &mut self,
        name: &str,
        n: u64,
    ) -> Result<bool, SerializationError> {
        self.read_recd_header_at(name, n, 0)
    }

    fn read_recd_header_at(
        &mut self,
        name: &str,
        n: u64,
        version: u8,
    ) -> Result<bool, SerializationError> {
        match self.read_array_header()? {
            Some(len) if len == n => Ok(false),
            Some(len) => Err(SerializationError::CborDecode(format!(
                "{name}: expected array({n}), got array({len})"
            ))),
            None if version >= RECD_FIELD_READING_VERSION => Ok(true),
            None => {
                self.expect_recd_break(name)?;
                Ok(false)
            }
        }
    }

    /// The break of a `RecD` record that is indefinite below decoder version 12: it must sit
    /// IMMEDIATELY after the `9f` head (`decodeListLikeT`: `decodeBreakOr` before any field,
    /// else "Excess terms in array"). The fields follow as siblings of the record.
    pub fn expect_recd_break(&mut self, name: &str) -> Result<(), SerializationError> {
        match self.peek_byte() {
            Some(0xff) => {
                self.inner.set_position(self.inner.position() + 1);
                Ok(())
            }
            _ => Err(SerializationError::CborDecode(format!(
                "{name}: an indefinite RecD record must be 9f ff <fields> below decoder \
                 version {RECD_FIELD_READING_VERSION} (decodeBreakOr right after the head: \
                 \"Excess terms in array\")"
            ))),
        }
    }

    /// Consume and return everything from the current position to the end of the input.
    pub fn take_rest(&mut self) -> &'b [u8] {
        let rest = self.origin.get(self.inner.position()..).unwrap_or(&[]);
        self.inner.set_position(self.origin.len());
        rest
    }

    /// Close a record opened with [`read_record_header`](Self::read_record_header):
    /// a no-op for a definite array, and the mandatory break for an indefinite one.
    pub fn close_record(&mut self, indefinite: bool) -> Result<(), SerializationError> {
        if indefinite {
            self.expect_break()
        } else {
            Ok(())
        }
    }

    /// Read the `m` of a native script `RequireMOf m [..]`.
    ///
    /// Haskell stores it as a signed machine `Int` (`RequireMOf !Int`,
    /// `Allegra/Scripts.hs:194`, `Shelley/Scripts.hs:104`) and decodes it with
    /// `decCBOR @Int` (`decodeInt`), so exactly the values in `[-2^63, 2^63 - 1]` are
    /// accepted and anything outside fails the decode. The value is returned
    /// unmodified: a negative `m` is satisfied by every set of signers and an `m` above
    /// the number of sub-scripts by none (`isValidMOf`), and the script HASH is taken
    /// over the original bytes, never over this value.
    pub fn read_native_script_threshold(&mut self) -> Result<i64, SerializationError> {
        let v = self.read_int()?;
        i64::try_from(v).map_err(|_| {
            SerializationError::CborDecode(format!(
                "native_script RequireMOf: {v} does not fit a machine Int"
            ))
        })
    }

    /// Close a sum record read with [`read_array_header`](Self::read_array_header)
    /// and a per-constructor `size` (tag included): the `matchSize` / `decodeBreakOr`
    /// tail of `decodeRecordSum`. A definite array must have declared exactly `size`
    /// elements; an indefinite one must be closed by a break.
    pub fn close_sum_record(
        &mut self,
        declared: Option<u64>,
        size: u64,
    ) -> Result<(), SerializationError> {
        match declared {
            Some(n) if n == size => Ok(()),
            Some(n) => Err(SerializationError::CborDecode(format!(
                "sum record: declared array({n}) but the constructor has {size} elements"
            ))),
            None => self.expect_break(),
        }
    }

    /// Skip over exactly one CBOR value at the current position.
    ///
    /// Delegates to `crate::haskell_snapshot::cbor_utils::skip_cbor_value` which has
    /// been validated against the Haskell node's CBOR encoder and handles the full
    /// CBOR grammar including indefinite-length types, tags, and deeply nested structures.
    pub fn skip(&mut self) -> Result<(), SerializationError> {
        let pos = self.inner.position();
        let remaining = &self.origin[pos..];
        let consumed = skip_cbor_value(remaining)?;
        self.inner.set_position(pos + consumed);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Array / map header readers
    // -------------------------------------------------------------------------

    /// Read an array header and return the length, or `None` for indefinite.
    ///
    /// Advances the position past the header byte(s) only; the caller must then
    /// read `n` items (or items until break for indefinite).
    ///
    /// This is the low-level primitive. Most callers should use [`read_array`].
    pub fn read_array_header(&mut self) -> Result<Option<u64>, SerializationError> {
        self.inner
            .array()
            .map_err(|e| SerializationError::CborDecode(format!("array header: {e}")))
    }

    /// Read a map header and return the entry count, or `None` for indefinite.
    ///
    /// Advances the position past the header byte(s) only.
    pub fn read_map_header(&mut self) -> Result<Option<u64>, SerializationError> {
        self.inner
            .map()
            .map_err(|e| SerializationError::CborDecode(format!("map header: {e}")))
    }

    /// Probe the array length at the current position **without** advancing.
    ///
    /// Returns `Some(n)` for a definite-length array of `n` items, or `None`
    /// for an indefinite-length array. Returns an error if the current value is
    /// not an array.
    pub fn probe_array_len(&mut self) -> Result<Option<u64>, SerializationError> {
        let saved = self.inner.position();
        let result = self.read_array_header()?;
        // Restore position — the caller is only probing.
        self.inner.set_position(saved);
        Ok(result)
    }

    /// Probe the map length at the current position **without** advancing.
    ///
    /// Returns `Some(n)` for a definite-length map, or `None` for indefinite.
    /// Returns an error if the current value is not a map.
    pub fn probe_map_len(&mut self) -> Result<Option<u64>, SerializationError> {
        let saved = self.inner.position();
        let result = self.read_map_header()?;
        self.inner.set_position(saved);
        Ok(result)
    }

    // -------------------------------------------------------------------------
    // Structural readers
    // -------------------------------------------------------------------------

    /// Read a CBOR set, optionally prefixed with tag 258.
    ///
    /// Conway-era CDDL defines sets as `#6.258([* a])`. Pre-Conway eras use
    /// plain arrays. This method handles both transparently:
    ///
    /// - If the next byte is the tag-258 header (`0xd9 0x01 0x02`), it is consumed.
    /// - Then a definite- or indefinite-length array is read and each item decoded
    ///   with `item`.
    ///
    /// The tag is accepted only at decoder version 9 and above (see
    /// [`Reader::strip_optional_set_tag`]): a reader made with [`Reader::for_era`] for a
    /// pre-Conway era refuses it.
    pub fn read_set<T, F>(&mut self, item: F) -> Result<Vec<T>, SerializationError>
    where
        F: FnMut(&mut Reader<'b>) -> Result<T, SerializationError>,
    {
        self.strip_optional_set_tag()?;
        // Now read the array body.
        self.read_array(item)
    }

    /// Consume an optional set tag in front of a set array.
    ///
    /// Haskell's `decodeSetLikeEnforceNoDuplicates` / `decodeSet` peek the token type and,
    /// for a `TypeTag`, run `decodeSetTag`: `decodeTag` (cborg accepts ANY head width for
    /// the tag value, e.g. `d9 0102`, `da 00000102`, `db 0000000000000102`) and then
    /// `when (t /= setTag) $ cborError $ DecoderErrorUnknownTag "Set" t`. So the tag must
    /// have the VALUE 258 however it is encoded, and any other tag is a decode failure.
    ///
    /// The tag is only permitted from decoder version [`SET_TAG_VERSION`] (9): `decodeSet`
    /// below it is `Set.fromList <$> decodeCollection decodeListLenOrIndef valueDecoder`,
    /// which fails on a tag token (`Decoder.hs` L931-952, "Set tag 258 is not permitted" for
    /// `[>= 2, < 9]`); `decodeAnnSet` guards `allowTag setTag` with `whenDecoderVersionAtLeast
    /// (natVersion @9)` (`Annotated.hs` L236-239). A reader below 9 is a pre-Conway era's
    /// ([`Reader::for_era`]), so a historical block that wrote a set behind the tag is refused,
    /// as cardano-node refuses it.
    fn strip_optional_set_tag(&mut self) -> Result<(), SerializationError> {
        if self.peek_major()? == Type::Tag {
            if self.decoder_version < SET_TAG_VERSION {
                return Err(SerializationError::CborDecode(format!(
                    "set: tag {TAG_SET} is not permitted below decoder version {SET_TAG_VERSION} \
                     (decoding at version {})",
                    self.decoder_version
                )));
            }
            let tag = self.read_tag()?;
            if tag != TAG_SET {
                return Err(SerializationError::CborDecode(format!(
                    "set: unknown tag {tag} (expected {TAG_SET})"
                )));
            }
        }
        Ok(())
    }

    /// Read a CBOR set, optionally prefixed with tag 258, **rejecting duplicate
    /// elements** (Conway PV9+ semantics).
    ///
    /// This is the strict counterpart to [`read_set`]. Use it only at Conway-era
    /// (and later) decoder sites, which are statically protocol-version 9 or
    /// above. Pre-Conway eras must keep using the lenient [`read_set`].
    ///
    /// # Upstream parity
    ///
    /// `cardano-ledger-binary`'s `decodeSet` is protocol-version gated: at PV9+
    /// it routes through `decodeSetEnforceNoDuplicates` →
    /// `decodeListLikeEnforceNoDuplicates`, which decodes every physical array
    /// element, inserts them into a `Set` (Ord-dedup), then does
    /// `when (len /= count) $ fail` — where `count` is the number of physical
    /// elements decoded and `len` is the size of the deduplicated `Set`. Any
    /// duplicate makes `len < count` and hard-fails the whole decode. Pre-PV9 is
    /// lenient (`Set.fromList` silently drops duplicates). Ordering is never
    /// enforced (the tag-258 prefix is optional and elements are not required to
    /// be sorted), so this method preserves wire order and only rejects dups.
    ///
    /// # Duplicate detection
    ///
    /// Duplicates are detected by the **raw CBOR byte span** of each decoded
    /// element (captured via `position`/`slice_from`), tracked in a
    /// `HashSet<Vec<u8>>`. For canonical on-chain CBOR this coincides exactly
    /// with Haskell's value-`Ord` dedup, because each value has a single
    /// canonical encoding. Residual edge: two *non-canonical* encodings of the
    /// same value with *different* bytes would pass raw-byte dedup here but be
    /// rejected by Haskell's value-`Ord` dedup — a theoretical adversarial case
    /// that does not arise for canonically-encoded chain data.
    pub fn read_set_strict<T, F>(&mut self, mut item: F) -> Result<Vec<T>, SerializationError>
    where
        F: FnMut(&mut Reader<'b>) -> Result<T, SerializationError>,
    {
        // Strip the optional tag-258 header exactly as `read_set` does.
        self.strip_optional_set_tag()?;

        // Decode the array body, counting physical elements and tracking the
        // raw byte span of each so that any duplicate is a hard error.
        let len = self.read_array_header()?;
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        match len {
            Some(n) => {
                let mut out = Vec::with_capacity(self.safe_alloc_capacity(n));
                for _ in 0..n {
                    let start = self.inner.position();
                    let value = item(self)?;
                    let raw = self.slice_from(start).to_vec();
                    if !seen.insert(raw) {
                        return Err(SerializationError::CborDecode(
                            "set: duplicate element".to_string(),
                        ));
                    }
                    out.push(value);
                }
                Ok(out)
            }
            None => {
                // Indefinite-length: read until the break byte.
                let mut out = Vec::new();
                loop {
                    let ty = self.peek_major()?;
                    if ty == Type::Break {
                        let pos = self.inner.position();
                        self.inner.set_position(pos + 1);
                        break;
                    }
                    let start = self.inner.position();
                    let value = item(self)?;
                    let raw = self.slice_from(start).to_vec();
                    if !seen.insert(raw) {
                        return Err(SerializationError::CborDecode(
                            "set: duplicate element".to_string(),
                        ));
                    }
                    out.push(value);
                }
                Ok(out)
            }
        }
    }

    /// Read a definite- or indefinite-length CBOR array, decoding each item.
    ///
    /// For indefinite-length arrays the reader stops at the CBOR break byte (0xff).
    pub fn read_array<T, F>(&mut self, mut item: F) -> Result<Vec<T>, SerializationError>
    where
        F: FnMut(&mut Reader<'b>) -> Result<T, SerializationError>,
    {
        let len = self.read_array_header()?;
        match len {
            Some(n) => {
                let mut out = Vec::with_capacity(self.safe_alloc_capacity(n));
                for _ in 0..n {
                    out.push(item(self)?);
                }
                Ok(out)
            }
            None => {
                // Indefinite-length: read until break byte.
                let mut out = Vec::new();
                loop {
                    let ty = self.peek_major()?;
                    if ty == Type::Break {
                        // Consume the break byte.
                        let pos = self.inner.position();
                        self.inner.set_position(pos + 1);
                        break;
                    }
                    out.push(item(self)?);
                }
                Ok(out)
            }
        }
    }

    /// Cap the initial allocation for a peer-controlled CBOR length header.
    ///
    /// Every CBOR value occupies at least one byte, so a declared array/map
    /// length larger than the number of bytes still in the input cannot
    /// honestly represent that many items. Clamping `Vec::with_capacity` to
    /// `min(declared, remaining_bytes)` prevents an attacker from forcing a
    /// multi-exabyte allocation via a single forged length header
    /// (audit #544 / #554).
    ///
    /// This is a *hint only*. The decode loop still runs `n` iterations and
    /// errors out the moment a per-item decode hits end-of-input, so an
    /// over-declared length is rejected within microseconds.
    pub(crate) fn safe_alloc_capacity(&self, declared: u64) -> usize {
        let pos = self.inner.position();
        let remaining_bytes = self.origin.len().saturating_sub(pos);
        usize::try_from(declared)
            .unwrap_or(usize::MAX)
            .min(remaining_bytes)
    }

    /// Iterate the items of an array (definite or indefinite) without buffering
    /// the items into a `Vec`. Invokes `item(self)` for each element; for an
    /// indefinite-length array the loop stops at the CBOR break byte. Use this
    /// when the per-item handling needs the [`Reader`] state directly (e.g. to
    /// build `KeepRaw` wrappers) and a regular `Vec` of values is undesirable.
    pub fn for_each_array_item<F>(&mut self, mut item: F) -> Result<(), SerializationError>
    where
        F: FnMut(&mut Reader<'b>) -> Result<(), SerializationError>,
    {
        let len = self.read_array_header()?;
        match len {
            Some(n) => {
                for _ in 0..n {
                    item(self)?;
                }
            }
            None => loop {
                let ty = self.peek_major()?;
                if ty == Type::Break {
                    let pos = self.inner.position();
                    self.inner.set_position(pos + 1);
                    break;
                }
                item(self)?;
            },
        }
        Ok(())
    }

    /// Iterate the entries of a map (definite or indefinite). The closure must
    /// consume exactly one CBOR key + one CBOR value per call. For
    /// indefinite-length maps the loop stops at the CBOR break byte.
    pub fn for_each_map_entry<F>(&mut self, mut entry: F) -> Result<(), SerializationError>
    where
        F: FnMut(&mut Reader<'b>) -> Result<(), SerializationError>,
    {
        let len = self.read_map_header()?;
        match len {
            Some(n) => {
                for _ in 0..n {
                    entry(self)?;
                }
            }
            None => loop {
                let ty = self.peek_major()?;
                if ty == Type::Break {
                    let pos = self.inner.position();
                    self.inner.set_position(pos + 1);
                    break;
                }
                entry(self)?;
            },
        }
        Ok(())
    }

    /// Iterate the entries of a SparseKeyed *field map* (definite or indefinite),
    /// reading the uint field key for each entry and **rejecting a duplicate
    /// field key**.
    ///
    /// Unlike [`for_each_map_entry`](Self::for_each_map_entry) (last-wins,
    /// lenient), this mirrors Haskell cardano-ledger's `decodeSparseKeyed` /
    /// `applyField`, which tracks the set of seen field keys (`Set Word`) and
    /// hard-fails on the first repeat (`if Set.member key seen then
    /// duplicateKey`). That duplicate-field-key rejection is **un-gated** (no
    /// `ifDecoderVersionAtLeast`), so it applies at every protocol version,
    /// including pre-Conway and live PV11.
    ///
    /// The key passed to `entry` is the decoded uint; the helper has already
    /// consumed it, so the closure consumes only the value. Wire order is
    /// preserved and the first duplicate aborts the decode.
    ///
    /// Only the *field* maps of SparseKeyed structures (tx body, witness set,
    /// map-form TxOut, aux-data tag-259 inner map) get this strictness. The plain
    /// `Map` decoders (transaction metadata label maps, withdrawals, voting
    /// procedures, the block aux-data `IntMap`) follow `decodeMap`'s
    /// version-dependent rule instead, see [`read_decode_map`](Self::read_decode_map);
    /// `Metadatum::Map` is a list of pairs and keeps every repeat.
    pub fn for_each_field_entry<F>(&mut self, mut entry: F) -> Result<(), SerializationError>
    where
        F: FnMut(&mut Reader<'b>, u64) -> Result<(), SerializationError>,
    {
        let mut seen = std::collections::HashSet::<u64>::new();
        let len = self.read_map_header()?;
        match len {
            Some(n) => {
                for _ in 0..n {
                    let key = self.read_uint()?;
                    if !seen.insert(key) {
                        return Err(SerializationError::CborDecode(format!(
                            "duplicate field key {key}"
                        )));
                    }
                    entry(self, key)?;
                }
            }
            None => loop {
                let ty = self.peek_major()?;
                if ty == Type::Break {
                    let pos = self.inner.position();
                    self.inner.set_position(pos + 1);
                    break;
                }
                let key = self.read_uint()?;
                if !seen.insert(key) {
                    return Err(SerializationError::CborDecode(format!(
                        "duplicate field key {key}"
                    )));
                }
                entry(self, key)?;
            },
        }
        Ok(())
    }

    /// Read a definite- or indefinite-length CBOR map, decoding each key-value pair.
    ///
    /// Entries are returned in the order they appear in the input; no deduplication
    /// or ordering is applied. Duplicate keys keep the last value (Haskell behaviour).
    pub fn read_map<K, V, FK, FV>(
        &mut self,
        mut k: FK,
        mut v: FV,
    ) -> Result<Vec<(K, V)>, SerializationError>
    where
        FK: FnMut(&mut Reader<'b>) -> Result<K, SerializationError>,
        FV: FnMut(&mut Reader<'b>) -> Result<V, SerializationError>,
    {
        let len = self.read_map_header()?;
        match len {
            Some(n) => {
                let mut out = Vec::with_capacity(self.safe_alloc_capacity(n));
                for _ in 0..n {
                    let key = k(self)?;
                    let val = v(self)?;
                    out.push((key, val));
                }
                Ok(out)
            }
            None => {
                let mut out = Vec::new();
                loop {
                    let ty = self.peek_major()?;
                    if ty == Type::Break {
                        let pos = self.inner.position();
                        self.inner.set_position(pos + 1);
                        break;
                    }
                    let key = k(self)?;
                    let val = v(self)?;
                    out.push((key, val));
                }
                Ok(out)
            }
        }
    }

    /// Read a CBOR map the way Haskell's `decodeMap` / `decodeMapByKey` / `decodeIntMap`
    /// do, and collect it into a `BTreeMap`. The duplicate-key rule follows the reader's
    /// decoder version ([`Reader::decoder_version`], the era's `eraProtVerLow`).
    ///
    /// cardano-ledger-binary `Decoding/Decoder.hs` L770-820 (rev 95b369053fd3), the
    /// doc comment and body of `decodeMapByKey`:
    ///
    /// - version >= 9: `decodeMapLikeEnforceNoDuplicates` (L824-846). The map is read as a
    ///   list of pairs and `Map.size` is compared with the count of pairs read; a mismatch
    ///   fails with "Final number of elements: <n> does not match the total count that was
    ///   decoded: <m>" (`decodeListLikeEnforceNoDuplicates`, L1033-1047).
    /// - 2 <= version < 9: `Map.fromList <$> decodeCollection ...`, a repeated key keeps
    ///   the LAST value.
    /// - version < 2: the canonical-order `decodeMapSkel`. Not modelled: only Byron
    ///   (`ProtVerLow ByronEra = 0`) decodes below 2, and Byron data never reaches this
    ///   function (it has its own decoder).
    ///
    /// **Pre-Conway data must be read through [`Reader::for_era`].** [`Reader::new`] means
    /// decoder version 9, so a plain reader refuses a repeat Haskell accepts below version 9.
    ///
    /// The rule is the same for definite and indefinite maps. The repeat is reported
    /// after the whole map is read, like Haskell; the refusal itself is what matters.
    pub fn read_decode_map<K, V, FK, FV>(
        &mut self,
        k: FK,
        v: FV,
    ) -> Result<std::collections::BTreeMap<K, V>, SerializationError>
    where
        K: Ord,
        FK: FnMut(&mut Reader<'b>) -> Result<K, SerializationError>,
        FV: FnMut(&mut Reader<'b>) -> Result<V, SerializationError>,
    {
        let pairs = self.read_map(k, v)?;
        let count = pairs.len();
        // Explicit insert loop: the last value for a repeated key wins (`Map.fromList`).
        let mut map = std::collections::BTreeMap::new();
        for (key, value) in pairs {
            map.insert(key, value);
        }
        if self.decoder_version >= 9 && map.len() != count {
            return Err(SerializationError::CborDecode(format!(
                "Final number of elements: {} does not match the total count that was \
                 decoded: {count}",
                map.len()
            )));
        }
        Ok(map)
    }

    /// [`Reader::read_decode_map`] for a map the public types hold as an ordered `Vec` of pairs
    /// (MIR credentials, the pre-Conway proposed updates): the same duplicate rule, and below
    /// version 9 the repeated key keeps its LAST value (`Map.fromList`), at the position of the
    /// last occurrence, so a consumer that walks the pairs sees each key once.
    pub fn read_decode_pairs<K, V, FK, FV>(
        &mut self,
        k: FK,
        v: FV,
    ) -> Result<Vec<(K, V)>, SerializationError>
    where
        K: Ord + Clone,
        FK: FnMut(&mut Reader<'b>) -> Result<K, SerializationError>,
        FV: FnMut(&mut Reader<'b>) -> Result<V, SerializationError>,
    {
        let pairs = self.read_map(k, v)?;
        let count = pairs.len();
        let mut last = std::collections::BTreeMap::new();
        for (i, (key, _)) in pairs.iter().enumerate() {
            last.insert(key.clone(), i);
        }
        if last.len() == count {
            return Ok(pairs);
        }
        if self.decoder_version >= 9 {
            return Err(SerializationError::CborDecode(format!(
                "Final number of elements: {} does not match the total count that was \
                 decoded: {count}",
                last.len()
            )));
        }
        Ok(pairs
            .into_iter()
            .enumerate()
            .filter(|(i, (key, _))| last.get(key) == Some(i))
            .map(|(_, pair)| pair)
            .collect())
    }

    // -------------------------------------------------------------------------
    // Primitive readers
    // -------------------------------------------------------------------------

    /// Read a definite-length CBOR byte string (major type 2), returning a
    /// zero-copy slice of the original buffer.
    ///
    /// Indefinite-length byte strings (0x5f) are rejected here; use
    /// [`read_indef_bytes`] or [`read_bytes_owned`] for those.
    pub fn read_bytes(&mut self) -> Result<&'b [u8], SerializationError> {
        self.inner
            .bytes()
            .map_err(|e| SerializationError::CborDecode(format!("bytes: {e}")))
    }

    /// The decoder version from which Haskell's `decodeBytes` / `decodeString` also accept an
    /// indefinite-length (chunked) string:
    /// `ifDecoderVersionAtLeast (natVersion @12) decodeBytesDefOrIndef decodeBytesDefinite`
    /// (`Cardano.Ledger.Binary.Decoding.Decoder`, `decodeBytes`, and the same shape for
    /// `decodeString`).  Below it a chunked string is refused, exactly as cborg's plain
    /// `decodeBytes` does.
    pub(crate) const CHUNKED_STRING_VERSION: u8 = 12;

    /// Haskell's `decodeBytes`: a definite byte string as a zero-copy slice of the buffer, or,
    /// from decoder version [`Self::CHUNKED_STRING_VERSION`], an indefinite one with its chunks
    /// concatenated in wire order (`decodeBytesIndefLen`; each chunk must itself be a definite
    /// byte string).  Below that version an indefinite string is refused.
    ///
    /// The indefinite arm is an owned copy, NOT a slice of the original bytes.  Anything that
    /// must be hashed over wire bytes (a transaction id, a script hash) hashes the enclosing
    /// item's original bytes, never this value.
    pub fn read_bytes_cow(&mut self) -> Result<std::borrow::Cow<'b, [u8]>, SerializationError> {
        if self.decoder_version >= Self::CHUNKED_STRING_VERSION
            && self.peek_major()? == Type::BytesIndef
        {
            return Ok(std::borrow::Cow::Owned(self.read_indef_bytes()?));
        }
        Ok(std::borrow::Cow::Borrowed(self.read_bytes()?))
    }

    /// Haskell's `decodeString`: a definite text string as a zero-copy `&str`, or, from decoder
    /// version [`Self::CHUNKED_STRING_VERSION`], an indefinite one with its chunks concatenated
    /// (`decodeStringIndefLen`; each chunk a definite text string).  Below that version an
    /// indefinite string is refused.
    pub fn read_str_cow(&mut self) -> Result<std::borrow::Cow<'b, str>, SerializationError> {
        if self.decoder_version >= Self::CHUNKED_STRING_VERSION
            && self.peek_major()? == Type::StringIndef
        {
            return Ok(std::borrow::Cow::Owned(self.read_str_owned()?));
        }
        Ok(std::borrow::Cow::Borrowed(self.read_str()?))
    }

    /// Haskell's `decodeBytes` as an owned `Vec<u8>`: [`read_bytes_cow`](Self::read_bytes_cow)
    /// copied out. A definite byte string at any version; an indefinite (chunked) one, with its
    /// chunks concatenated, ONLY from decoder version [`Self::CHUNKED_STRING_VERSION`]. Below it
    /// a chunked string is a decode error.
    ///
    /// This is the reader for every `ByteString` / `ShortByteString` / `ByteArray` field of the
    /// Shelley-family grammar (keys, signatures, chain codes, address and reward-account bytes,
    /// asset names, script bytes): each is `decodeBytes` or `decodeByteArray`, both gated at 12.
    /// Use it, never [`read_bytes_owned`](Self::read_bytes_owned), for a field read at a
    /// decoder version.
    pub fn read_bytes_vec(&mut self) -> Result<Vec<u8>, SerializationError> {
        Ok(self.read_bytes_cow()?.into_owned())
    }

    /// The decoder version from which a bootstrap `ChainCode` must be 32 bytes.
    const CHAIN_CODE_SIZE_VERSION: u8 = 12;
    /// An Ed25519 verification key (`VKey`, `decodeFixedSized`): 32 bytes.
    pub(crate) const WITNESS_VKEY_SIZE: usize = 32;
    /// An Ed25519 signature (`SignedDSIGN`, `decodeFixedSized`): 64 bytes.
    pub(crate) const WITNESS_SIGNATURE_SIZE: usize = 64;

    /// Haskell's `decodeFixedSized` (`FSC.rawDecodeFixedSized =<< decodeBytes`,
    /// `Decoder.hs:365-366`): [`read_bytes_vec`](Self::read_bytes_vec), then the length must equal
    /// the type's fixed size or decoding fails. The length is checked AFTER chunks are
    /// concatenated.
    pub(crate) fn read_bytes_exact(
        &mut self,
        size: usize,
        what: &str,
    ) -> Result<Vec<u8>, SerializationError> {
        let bytes = self.read_bytes_vec()?;
        if bytes.len() != size {
            return Err(SerializationError::CborDecode(format!(
                "{what}: {} bytes, decodeFixedSized needs exactly {size}",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    /// A bootstrap witness `ChainCode` (`Keys/Bootstrap.hs:79-86`): a `ByteArray` of any length
    /// below decoder version 12, exactly 32 bytes from it (`whenDecoderVersionAtLeast (natVersion
    /// @12)`).
    pub(crate) fn read_chain_code(&mut self) -> Result<Vec<u8>, SerializationError> {
        let bytes = self.read_bytes_vec()?;
        if self.decoder_version >= Self::CHAIN_CODE_SIZE_VERSION && bytes.len() != 32 {
            return Err(SerializationError::CborDecode(format!(
                "ChainCode is expected to be 32 bytes in size, got {}",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    /// Read a CBOR byte string (definite or indefinite) and return an owned `Vec<u8>`, at EVERY
    /// decoder version.
    ///
    /// **Not version-gated.** Haskell refuses a chunked byte string below decoder version 12, so
    /// a Shelley-family field read through this accepts what the reference refuses. Use
    /// [`read_bytes_vec`](Self::read_bytes_vec) for those. The only legitimate callers are the
    /// ones whose Haskell decoder is NOT `decodeBytes`: the transaction metadatum (`decodeMetadatum` accepts both forms at every
    /// version) and the bignum mantissa of `read_bigint`. The set is pinned by the
    /// `read_bytes_owned_is_not_used_for_a_gated_field` test.
    ///
    /// For definite-length strings this copies the bytes once.
    /// For indefinite-length strings the chunks are concatenated.
    pub fn read_bytes_owned(&mut self) -> Result<Vec<u8>, SerializationError> {
        match self.peek_major()? {
            Type::BytesIndef => self.read_indef_bytes(),
            _ => Ok(self.read_bytes()?.to_vec()),
        }
    }

    /// Read a definite-length CBOR text string (major type 3), returning a
    /// zero-copy `&str` slice of the original buffer.
    ///
    /// Used for transaction metadata text values (`TransactionMetadatum::Text`).
    pub fn read_str(&mut self) -> Result<&'b str, SerializationError> {
        self.inner
            .str()
            .map_err(|e| SerializationError::CborDecode(format!("str: {e}")))
    }

    /// Read an indefinite-length CBOR byte string (`0x5f ... 0xff`), concatenating
    /// all chunks in wire order.
    ///
    /// Wire-order concatenation is load-bearing: Plutus `PlutusData` byte strings
    /// may be chunked across multiple CBOR byte string segments. Re-chunking or
    /// reordering would change the `script_data_hash`. This method preserves the
    /// concatenated content exactly as produced by the Haskell encoder.
    ///
    /// If the current value is a definite-length byte string, it is decoded as-is
    /// without copying.
    pub fn read_indef_bytes(&mut self) -> Result<Vec<u8>, SerializationError> {
        let ty = self.peek_major()?;
        if ty != Type::BytesIndef {
            // Definite-length fallback — still copy to satisfy the owned return.
            return Ok(self.read_bytes()?.to_vec());
        }
        // Consume the 0x5f header byte.
        let pos = self.inner.position();
        self.inner.set_position(pos + 1);

        let mut out = Vec::new();
        loop {
            let ty = self.peek_major()?;
            match ty {
                Type::Break => {
                    // Consume the break byte (0xff).
                    let pos = self.inner.position();
                    self.inner.set_position(pos + 1);
                    break;
                }
                Type::Bytes => {
                    let chunk = self.read_bytes()?;
                    out.extend_from_slice(chunk);
                }
                other => {
                    return Err(SerializationError::CborDecode(format!(
                        "read_indef_bytes: expected Bytes or Break, got {other}"
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Read a CBOR text string (definite or indefinite) and return an owned `String`.
    ///
    /// Mirrors the Haskell `decodeMetadatum` `TypeString` / `TypeStringIndef`
    /// arms in `libs/cardano-ledger-core/src/Cardano/Ledger/Metadata.hs`. The
    /// indefinite form (`0x7f <chunk>* 0xff`) is decoded by `decodeStringIndefLen`,
    /// which concatenates every chunk in wire order:
    ///
    /// ```haskell
    /// decodeStringIndefLen acc = do
    ///   stop <- decodeBreakOr
    ///   if stop then return $! T.concat (reverse acc)
    ///   else do { !str <- decodeString; decodeStringIndefLen (str : acc) }
    /// ```
    ///
    /// Wire-order concatenation is load-bearing for the same reason as
    /// [`Reader::read_indef_bytes`]: re-chunking would change the value.
    ///
    /// Note that, exactly as in Haskell, the chunk elements must themselves be
    /// definite-length text strings — a nested indefinite string is rejected.
    pub fn read_str_owned(&mut self) -> Result<String, SerializationError> {
        if self.peek_major()? != Type::StringIndef {
            // Definite-length fallback — copy to satisfy the owned return.
            return Ok(self.read_str()?.to_string());
        }
        // Consume the 0x7f header byte.
        let pos = self.inner.position();
        self.inner.set_position(pos + 1);

        let mut out = String::new();
        loop {
            match self.peek_major()? {
                Type::Break => {
                    // Consume the break byte (0xff).
                    let pos = self.inner.position();
                    self.inner.set_position(pos + 1);
                    break;
                }
                Type::String => out.push_str(self.read_str()?),
                other => {
                    return Err(SerializationError::CborDecode(format!(
                        "read_str_owned: expected String or Break, got {other}"
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Maximum length of a single `PlutusData` `ByteString` *leaf chunk*, in bytes.
    ///
    /// Mirrors the Haskell `plutus` `PlutusCore.Data.decodeData` "Note [The
    /// 64-byte limit]": `decodeBoundedBytes` / `decodeBoundedBytesIndefLen`
    /// reject any single CBOR byte-string chunk longer than 64 bytes. For the
    /// indefinite-length chunked form, the bound applies *per chunk* — the
    /// concatenated total may exceed 64 bytes across multiple `<= 64`-byte
    /// chunks. A zero-length chunk is permitted.
    pub(crate) const PLUTUS_DATA_BYTES_LEAF_MAX: usize = 64;

    /// Read a `PlutusData` `ByteString` *leaf* (definite or indefinite-length),
    /// enforcing the plutus 64-byte-per-chunk bound and returning an owned
    /// `Vec<u8>`.
    ///
    /// This is the bounded counterpart of [`Reader::read_bytes_owned`] /
    /// [`Reader::read_indef_bytes`], to be used **only** at `PlutusData` leaf
    /// sites (the `Bytes`/`BytesIndef` arms and the tag-2/tag-3 bignum
    /// mantissa). It matches Haskell `plutus`
    /// `PlutusCore.Data.decodeBoundedBytes` / `decodeBoundedBytesIndefLen`:
    ///
    /// - A single **definite**-length byte string longer than 64 bytes is
    ///   rejected.
    /// - For the **indefinite**-length chunked form, *each individual chunk*
    ///   must be `<= 64` bytes (any single chunk `> 64` is rejected); the
    ///   concatenated total is **not** bounded. A zero-length chunk is allowed.
    ///
    /// The generic readers ([`Reader::read_bytes_owned`],
    /// [`Reader::read_indef_bytes`]) deliberately stay unbounded — they serve
    /// non-`PlutusData` callers (Ed25519 vkeys, KES/VRF, native + Plutus script
    /// blobs which routinely exceed 64 bytes, addresses, asset names, metadata)
    /// that are *not* subject to the plutus 64-byte rule.
    pub(crate) fn read_bounded_plutus_bytes(&mut self) -> Result<Vec<u8>, SerializationError> {
        match self.peek_major()? {
            Type::BytesIndef => {
                // Consume the 0x5f header byte.
                let pos = self.inner.position();
                self.inner.set_position(pos + 1);

                let mut out = Vec::new();
                loop {
                    let ty = self.peek_major()?;
                    match ty {
                        Type::Break => {
                            // Consume the break byte (0xff).
                            let pos = self.inner.position();
                            self.inner.set_position(pos + 1);
                            break;
                        }
                        Type::Bytes => {
                            let chunk = self.read_bytes()?;
                            if chunk.len() > Self::PLUTUS_DATA_BYTES_LEAF_MAX {
                                return Err(SerializationError::CborDecode(format!(
                                    "PlutusData ByteString leaf exceeds 64 bytes \
                                     (indefinite-length chunk of {} bytes)",
                                    chunk.len()
                                )));
                            }
                            out.extend_from_slice(chunk);
                        }
                        other => {
                            return Err(SerializationError::CborDecode(format!(
                                "read_bounded_plutus_bytes: expected Bytes or Break, got {other}"
                            )));
                        }
                    }
                }
                Ok(out)
            }
            _ => {
                let bytes = self.read_bytes()?;
                if bytes.len() > Self::PLUTUS_DATA_BYTES_LEAF_MAX {
                    return Err(SerializationError::CborDecode(format!(
                        "PlutusData ByteString leaf exceeds 64 bytes \
                         (definite-length string of {} bytes)",
                        bytes.len()
                    )));
                }
                Ok(bytes.to_vec())
            }
        }
    }

    /// Read a CBOR unsigned integer (major type 0).
    pub fn read_uint(&mut self) -> Result<u64, SerializationError> {
        self.inner
            .u64()
            .map_err(|e| SerializationError::CborDecode(format!("uint: {e}")))
    }

    /// Read a CBOR integer (major type 0 or 1), returning an `i128` to handle
    /// the full signed range without overflow.
    ///
    /// CBOR major-type-1 encodes negative integers as `-1 - n` where `n` is the
    /// encoded magnitude. The `minicbor::Int` type covers the exact range
    /// `[-2^64, 2^64 - 1]` which exceeds `i64` and `i128::MIN`.
    pub fn read_int(&mut self) -> Result<i128, SerializationError> {
        let pos = self.inner.position();
        let ty = self.peek_major()?;
        match ty {
            Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
                let v = self
                    .inner
                    .u64()
                    .map_err(|e| SerializationError::CborDecode(format!("int/uint: {e}")))?;
                Ok(v as i128)
            }
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Int => {
                // minicbor::Int covers the range; conversion to i128 is infallible.
                let v: minicbor::data::Int = self
                    .inner
                    .int()
                    .map_err(|e| SerializationError::CborDecode(format!("int: {e}")))?;
                Ok(i128::from(v))
            }
            other => Err(SerializationError::CborDecode(format!(
                "read_int: expected integer, got {other} at position {pos}"
            ))),
        }
    }

    /// Refuse a bignum whose tag head is not the one-byte `0xc2` / `0xc3`.
    ///
    /// cborg's `decodeInteger` (`tryConsumeInteger`, cborg 0.2.10 `Codec/CBOR/Read.hs`) reads a
    /// bignum only from the heads `0xc2` (`readBigUInt`) and `0xc3` (`readBigNInt`); every other
    /// first byte is `DecodeFailure`. Its `peekTokenType` agrees: `decodeTokenTypeTable` maps
    /// `encodeHeader 6 2` and `encodeHeader 6 3` to `TypeInteger` and every other tag head,
    /// including a wide `d8 02` / `d9 0002` / `da 00000002` / `db 00..02`, to `TypeTag` /
    /// `TypeTag64`, so plutus-core's `decodeData` routes a wide head to `decodeConstr`, which
    /// fails with "Unrecognized tag 2". Unlike every other tag in the ledger (read by VALUE,
    /// whatever its head width), a bignum tag is therefore recognised by its head BYTE.
    fn expect_inline_bignum_head(&self, what: &str) -> Result<(), SerializationError> {
        match self.peek_byte() {
            Some(0xc2) | Some(0xc3) => Ok(()),
            other => Err(SerializationError::CborDecode(format!(
                "{what}: a bignum tag must be the one-byte head 0xc2 or 0xc3, got head {other:02x?} \
                 at position {} (cborg decodeInteger reads no wider form)",
                self.inner.position()
            ))),
        }
    }

    /// Read a CBOR integer or bignum, returning an arbitrary-precision `BigInt`.
    ///
    /// Handles four CBOR shapes:
    /// - Major type 0 (unsigned): non-negative integer.
    /// - Major type 1 (negative): negative integer.
    /// - Tag 2 + bytestring: positive bignum (`value = bytes interpreted as big-endian u256+`).
    /// - Tag 3 + bytestring: negative bignum (`value = -1 - bytes_as_bigint`).
    ///
    /// This covers all integer encodings in Cardano Plutus data and protocol parameters.
    pub fn read_bigint(&mut self) -> Result<BigInt, SerializationError> {
        let pos = self.inner.position();
        let ty = self.peek_major()?;
        match ty {
            Type::Tag => {
                self.expect_inline_bignum_head("read_bigint")?;
                let tag_val = self
                    .inner
                    .tag()
                    .map_err(|e| SerializationError::CborDecode(format!("bigint tag: {e}")))?;
                match tag_val.as_u64() {
                    TAG_BIGNUM_POS => {
                        // CBOR §3.4.3 + Cardano `bounded_bytes`: bignum
                        // mantissa may be indefinite-length. See #673.
                        let bytes = self.read_bytes_owned()?;
                        Ok(BigInt::from_bytes_be(num_bigint::Sign::Plus, &bytes))
                    }
                    TAG_BIGNUM_NEG => {
                        let bytes = self.read_bytes_owned()?;
                        // value = -1 - n  where n = BigInt::from_bytes_be(+, bytes)
                        let magnitude = BigInt::from_bytes_be(num_bigint::Sign::Plus, &bytes);
                        Ok(-BigInt::from(1) - magnitude)
                    }
                    other => Err(SerializationError::CborDecode(format!(
                        "read_bigint: unexpected tag {other} at position {pos}"
                    ))),
                }
            }
            Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
                let v = self
                    .inner
                    .u64()
                    .map_err(|e| SerializationError::CborDecode(format!("bigint/uint: {e}")))?;
                Ok(BigInt::from(v))
            }
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Int => {
                let v: minicbor::data::Int = self
                    .inner
                    .int()
                    .map_err(|e| SerializationError::CborDecode(format!("bigint/int: {e}")))?;
                Ok(BigInt::from(i128::from(v)))
            }
            other => Err(SerializationError::CborDecode(format!(
                "read_bigint: expected integer or bignum tag, got {other} at position {pos}"
            ))),
        }
    }

    /// Read a `PlutusData` integer (small int **or** tag-2/tag-3 bignum),
    /// enforcing the plutus 64-byte-per-chunk bound on the bignum *mantissa*.
    ///
    /// This is the `PlutusData`-only counterpart of [`Reader::read_bigint`].
    /// The bignum mantissa is a `PlutusData` `ByteString` leaf, so it must obey
    /// Note [The 64-byte limit] just like the `Bytes`/`BytesIndef` leaf arms:
    /// a definite mantissa `> 64` bytes is rejected, and each indefinite
    /// mantissa chunk must be `<= 64` bytes (total unbounded).
    ///
    /// `read_bigint` itself is left unbounded so its (current and future)
    /// non-`PlutusData` callers are not over-restricted; only the `PlutusData`
    /// decode arms route bignums through this bounded helper.
    pub(crate) fn read_bounded_plutus_bigint(&mut self) -> Result<BigInt, SerializationError> {
        let pos = self.inner.position();
        let ty = self.peek_major()?;
        match ty {
            Type::Tag => {
                self.expect_inline_bignum_head("read_bounded_plutus_bigint")?;
                let tag_val = self
                    .inner
                    .tag()
                    .map_err(|e| SerializationError::CborDecode(format!("bigint tag: {e}")))?;
                match tag_val.as_u64() {
                    TAG_BIGNUM_POS => {
                        let bytes = self.read_bounded_plutus_bytes()?;
                        Ok(BigInt::from_bytes_be(num_bigint::Sign::Plus, &bytes))
                    }
                    TAG_BIGNUM_NEG => {
                        let bytes = self.read_bounded_plutus_bytes()?;
                        // value = -1 - n  where n = BigInt::from_bytes_be(+, bytes)
                        let magnitude = BigInt::from_bytes_be(num_bigint::Sign::Plus, &bytes);
                        Ok(-BigInt::from(1) - magnitude)
                    }
                    other => Err(SerializationError::CborDecode(format!(
                        "read_bounded_plutus_bigint: unexpected tag {other} at position {pos}"
                    ))),
                }
            }
            Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
                let v = self
                    .inner
                    .u64()
                    .map_err(|e| SerializationError::CborDecode(format!("bigint/uint: {e}")))?;
                Ok(BigInt::from(v))
            }
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Int => {
                let v: minicbor::data::Int = self
                    .inner
                    .int()
                    .map_err(|e| SerializationError::CborDecode(format!("bigint/int: {e}")))?;
                Ok(BigInt::from(i128::from(v)))
            }
            other => Err(SerializationError::CborDecode(format!(
                "read_bounded_plutus_bigint: expected integer or bignum tag, got {other} at position {pos}"
            ))),
        }
    }

    /// The decoder version from which a `BoundedRatio` reads its two terms as `Word64`
    /// instead of `Integer` (Dijkstra, `eraProtVerLow = 12`).
    pub(crate) const WORD64_RATIONAL_VERSION: u8 = 12;

    /// cborg's `decodeInteger` (`tryConsumeInteger`, cborg `Codec/CBOR/Read.hs`): any
    /// head width of a plain integer, or a bignum behind the ONE-byte head `0xc2` / `0xc3`
    /// whose mantissa is a DEFINITE byte string (`tryConsumeBytes`; an indefinite one fails).
    /// Unlike [`read_bigint`](Self::read_bigint), whose mantissa is the Plutus `bounded_bytes`
    /// and may be chunked.
    fn read_cbor_integer(&mut self) -> Result<BigInt, SerializationError> {
        match self.peek_byte() {
            Some(0xc2) | Some(0xc3) => {
                let negative = self.peek_byte() == Some(0xc3);
                self.inner
                    .tag()
                    .map_err(|e| SerializationError::CborDecode(format!("bignum tag: {e}")))?;
                let bytes = self.read_bytes()?;
                let magnitude = BigInt::from_bytes_be(num_bigint::Sign::Plus, bytes);
                Ok(if negative {
                    -BigInt::from(1) - magnitude
                } else {
                    magnitude
                })
            }
            _ => match self.peek_major()? {
                Type::U8
                | Type::U16
                | Type::U32
                | Type::U64
                | Type::I8
                | Type::I16
                | Type::I32
                | Type::I64
                | Type::Int => self.read_bigint(),
                other => Err(SerializationError::CborDecode(format!(
                    "integer: expected an integer or a bignum, got {other}"
                ))),
            },
        }
    }

    /// Read the `BoundedRatio b Word64` of the ledger (`UnitInterval`, `NonNegativeInterval`,
    /// `PositiveInterval`): a tag 30 behind a two-element list, reduced to lowest terms.
    ///
    /// cardano-ledger `95b369053fd3`, `Cardano/Ledger/BaseTypes.hs` `DecCBOR (BoundedRatio b a)`:
    ///
    /// ```haskell
    /// ifDecoderVersionAtLeast (natVersion @12)
    ///   ( do r <- decodeIntegralRational @a      -- tag 30, decodeList (decCBOR @Word64)
    ///        case boundRational r of ... )
    ///   (fromPlainDecoder fromCBOR)              -- decodeRationalWithTag, decodeInteger
    /// ```
    ///
    /// Below decoder version 12 the terms are `Integer`s (`Binary/Plain.hs`
    /// `decodeRationalWithTag`: `decodeCollectionWithLen decodeListLenOrIndef decodeInteger`),
    /// so `[-1, -2]` and a bignum pair such as `[2^65, 2^66]` are both 1/2; from 12 they are
    /// `Word64`s. Either way a zero denominator fails, GHC's `%` reduces to lowest terms with a
    /// positive denominator, and `boundRational` (`fromRationalBoundedRatio`) then refuses a
    /// value whose reduced numerator or denominator is outside `Word64` (a negative value
    /// included). The per-type range is checked by [`read_unit_interval`](Self::read_unit_interval)
    /// and its siblings.
    ///
    /// Tag 30 is read by value, whatever its head width (`assertTag`); a definite or an
    /// indefinite list is accepted, but exactly two terms (`DecoderErrorSizeMismatch`).
    pub fn read_rational(&mut self) -> Result<Rational, SerializationError> {
        let pos = self.inner.position();
        // Consume tag 30.
        let tag = self
            .inner
            .tag()
            .map_err(|e| SerializationError::CborDecode(format!("rational tag: {e}")))?;
        if tag.as_u64() != TAG_RATIONAL {
            return Err(SerializationError::CborDecode(format!(
                "read_rational: expected tag 30, got tag {} at position {pos}",
                tag.as_u64()
            )));
        }
        let arr_len = self.read_array_header()?;
        if !matches!(arr_len, Some(2) | None) {
            return Err(SerializationError::CborDecode(format!(
                "read_rational: expected array(2), got {arr_len:?} at position {pos}"
            )));
        }
        let (mut numerator, mut denominator) =
            if self.decoder_version >= Self::WORD64_RATIONAL_VERSION {
                (
                    BigInt::from(self.read_uint()?),
                    BigInt::from(self.read_uint()?),
                )
            } else {
                (self.read_cbor_integer()?, self.read_cbor_integer()?)
            };
        if arr_len.is_none() {
            self.expect_break()?;
        }
        if denominator == BigInt::from(0) {
            return Err(SerializationError::CborDecode(
                "read_rational: denominator is zero".into(),
            ));
        }
        // GHC's `%`: divide by the gcd and keep the denominator positive. The on-chain
        // `Rational` is always built this way, so a non-reduced pair (9/18) is stored as 1/2
        // (it would otherwise re-encode byte-differently in state dumps and PParams queries).
        if denominator < BigInt::from(0) {
            numerator = -numerator;
            denominator = -denominator;
        }
        if numerator.sign() == num_bigint::Sign::Minus {
            // a negative value is outside every `BoundedRatio`: no need to reduce it
            return Err(SerializationError::CborDecode(format!(
                "BoundedRatio: negative value ({} / {} bit terms, position {pos})",
                numerator.bits(),
                denominator.bits()
            )));
        }
        if numerator == denominator {
            // exact, and skips the gcd of two equal multi-kilobyte terms
            numerator = BigInt::from(1);
            denominator = BigInt::from(1);
        } else if numerator == BigInt::from(0) {
            denominator = BigInt::from(1);
        } else {
            match bounded_gcd(&numerator, &denominator, MAX_WORD64_EUCLID_STEPS) {
                Some((g, _)) => {
                    numerator /= &g;
                    denominator /= &g;
                }
                // see `MAX_WORD64_EUCLID_STEPS`: the reduced ratio cannot fit Word64
                None => {
                    return Err(SerializationError::CborDecode(format!(
                        "BoundedRatio: reduced ratio is outside Word64 ({} / {} bit terms, \
                         position {pos})",
                        numerator.bits(),
                        denominator.bits()
                    )));
                }
            }
        }
        // `boundRational`: n and d must fit a Word64 (a negative numerator never does).
        match (u64::try_from(&numerator), u64::try_from(&denominator)) {
            (Ok(numerator), Ok(denominator)) => Ok(Rational {
                numerator,
                denominator,
            }),
            _ => Err(SerializationError::CborDecode(format!(
                "BoundedRatio: reduced numerator ({} bits, {:?}) / denominator ({} bits) is outside Word64 (position {pos})",
                numerator.bits(),
                numerator.sign(),
                denominator.bits()
            ))),
        }
    }

    /// `UnitInterval`: `[0, 1]` (`Bounded` instance in `BaseTypes.hs`).
    pub fn read_unit_interval(&mut self) -> Result<Rational, SerializationError> {
        let r = self.read_rational()?;
        if r.numerator > r.denominator {
            return Err(SerializationError::CborDecode(format!(
                "BoundedRatio: {}/{} is above 1 (UnitInterval)",
                r.numerator, r.denominator
            )));
        }
        Ok(r)
    }

    /// `NonNegativeInterval`: `[0, maxBound]`. Every reduced `Word64` pair already lies in it
    /// (`maxBound = maxBound % 1`), so the `Word64` bound of [`read_rational`](Self::read_rational)
    /// is the whole check.
    pub fn read_non_negative_interval(&mut self) -> Result<Rational, SerializationError> {
        self.read_rational()
    }

    /// `PositiveInterval`: `[1 % 10^19, maxBound]` (`positiveIntervalEpsilon`, `BaseTypes.hs`):
    /// a value below `10^-19`, zero included, fails the decode.
    pub fn read_positive_interval(&mut self) -> Result<Rational, SerializationError> {
        let r = self.read_rational()?;
        let (n, d) = (u128::from(r.numerator), u128::from(r.denominator));
        if n * 10_000_000_000_000_000_000u128 < d {
            return Err(SerializationError::CborDecode(
                "BoundedRatio: PositiveInterval below 1 % 10^19".into(),
            ));
        }
        Ok(r)
    }

    /// Read a CBOR boolean value (`true` / `false`).
    pub fn read_bool(&mut self) -> Result<bool, SerializationError> {
        self.inner
            .bool()
            .map_err(|e| SerializationError::CborDecode(format!("bool: {e}")))
    }

    /// Read a CBOR null value (`0xf6`).
    ///
    /// Returns an error if the current value is not null.
    pub fn read_null(&mut self) -> Result<(), SerializationError> {
        self.inner
            .null()
            .map_err(|e| SerializationError::CborDecode(format!("null: {e}")))
    }

    /// Read a CBOR tag value and advance past it.
    ///
    /// Returns the numeric tag value. Unlike [`expect_tag`], this does not
    /// check the value — callers can switch on it themselves.
    pub fn read_tag(&mut self) -> Result<u64, SerializationError> {
        self.inner
            .tag()
            .map(|t| t.as_u64())
            .map_err(|e| SerializationError::CborDecode(format!("read_tag: {e}")))
    }

    /// Peek at the CBOR tag value at the current position **without** advancing.
    ///
    /// Returns an error if the current value is not a tag.
    pub fn probe_tag(&mut self) -> Result<u64, SerializationError> {
        let saved = self.inner.position();
        let tag_val = self.read_tag()?;
        self.inner.set_position(saved);
        Ok(tag_val)
    }

    /// Expect a specific CBOR tag at the current position and consume it.
    ///
    /// Advances past the tag header. Returns an error if the tag value does not
    /// match or if the current value is not a tag.
    pub fn expect_tag(&mut self, expected: u64) -> Result<(), SerializationError> {
        let pos = self.inner.position();
        let tag = self
            .inner
            .tag()
            .map_err(|e| SerializationError::CborDecode(format!("expect_tag({expected}): {e}")))?;
        if tag.as_u64() != expected {
            return Err(SerializationError::CborDecode(format!(
                "expect_tag: expected tag {expected}, got tag {} at position {pos}",
                tag.as_u64()
            )));
        }
        Ok(())
    }

    /// Read a tag 24 (embedded CBOR) byte string, returning the inner bytes.
    ///
    /// Tag 24 wraps a byte string whose content is itself valid CBOR. Used in
    /// Cardano for `InlineDatum` and some governance fields.
    pub fn read_embedded_cbor_bytes(
        &mut self,
    ) -> Result<std::borrow::Cow<'b, [u8]>, SerializationError> {
        self.expect_tag(TAG_EMBEDDED_CBOR)?;
        self.read_bytes_cow()
    }
}

// =========================================================================
// Tests
// =========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // `RecD` record headers (`Coders.hs:482`, `Decoder.hs:700-708`)
    // -----------------------------------------------------------------------

    /// Open a 2-field `RecD` record at `version`, read the two uint fields, close it, and
    /// require the whole input consumed.
    fn recd_pair(bytes: &[u8], version: u8, ungated: bool) -> Result<(u64, u64), String> {
        let mut r = Reader::new(bytes).with_decoder_version(version);
        let indef = if ungated {
            r.read_ungated_recd_header("pair", 2)
        } else {
            r.read_recd_header("pair", 2)
        }
        .map_err(|e| e.to_string())?;
        let a = r.read_uint().map_err(|e| e.to_string())?;
        let b = r.read_uint().map_err(|e| e.to_string())?;
        r.close_record(indef).map_err(|e| e.to_string())?;
        r.expect_end("pair").map_err(|e| e.to_string())?;
        Ok((a, b))
    }

    #[test]
    fn recd_header_below_version_12_reads_its_break_before_the_fields() {
        for v in [2u8, 5, 7, 9, 11] {
            assert_eq!(
                recd_pair(&[0x82, 0x01, 0x02], v, false),
                Ok((1, 2)),
                "definite v{v}"
            );
            assert_eq!(
                recd_pair(&[0x9f, 0xff, 0x01, 0x02], v, false),
                Ok((1, 2)),
                "break first v{v}"
            );
            assert!(
                recd_pair(&[0x9f, 0x01, 0x02, 0xff], v, false).is_err(),
                "fields first v{v}"
            );
            assert!(
                recd_pair(&[0x83, 0x01, 0x02, 0x03], v, false).is_err(),
                "wrong size v{v}"
            );
            assert!(
                recd_pair(&[0x9f, 0xff, 0xff, 0x01, 0x02], v, false).is_err(),
                "two breaks v{v}"
            );
        }
    }

    #[test]
    fn recd_header_from_version_12_reads_its_fields_before_the_break() {
        for v in [12u8, 13] {
            assert_eq!(
                recd_pair(&[0x82, 0x01, 0x02], v, false),
                Ok((1, 2)),
                "definite v{v}"
            );
            assert_eq!(
                recd_pair(&[0x9f, 0x01, 0x02, 0xff], v, false),
                Ok((1, 2)),
                "fields first v{v}"
            );
            assert!(
                recd_pair(&[0x9f, 0xff, 0x01, 0x02], v, false).is_err(),
                "break first v{v}"
            );
        }
    }

    #[test]
    fn an_ungated_recd_header_never_changes_form() {
        for v in [2u8, 9, 12, 20] {
            assert_eq!(
                recd_pair(&[0x9f, 0xff, 0x01, 0x02], v, true),
                Ok((1, 2)),
                "v{v}"
            );
            assert!(
                recd_pair(&[0x9f, 0x01, 0x02, 0xff], v, true).is_err(),
                "v{v}"
            );
        }
    }

    #[test]
    fn reader_decoder_version_follows_the_era() {
        use dugite_primitives::era::Era;
        assert_eq!(
            Reader::new(&[]).decoder_version(),
            PRE_DIJKSTRA_DECODER_VERSION
        );
        for (era, v) in [
            (Era::Byron, 0u8),
            (Era::Shelley, 2),
            (Era::Allegra, 3),
            (Era::Mary, 4),
            (Era::Alonzo, 5),
            (Era::Babbage, 7),
            (Era::Conway, 9),
            (Era::Dijkstra, 12),
        ] {
            assert_eq!(Reader::for_era(&[], era).decoder_version(), v, "{era:?}");
        }
        const { assert!(PRE_DIJKSTRA_DECODER_VERSION < RECD_FIELD_READING_VERSION) };
    }

    #[test]
    fn take_rest_consumes_everything_after_the_cursor() {
        let mut r = Reader::new(&[0x01, 0x82, 0x01, 0x02]);
        assert_eq!(r.read_uint().unwrap(), 1);
        assert_eq!(r.take_rest(), &[0x82, 0x01, 0x02][..]);
        assert!(r.expect_end("rest").is_ok());
        assert!(r.take_rest().is_empty());
    }

    // -----------------------------------------------------------------------
    // Helpers for building test CBOR
    // -----------------------------------------------------------------------

    /// Encode a definite-length uint (single byte if ≤ 23).
    fn cbor_uint(n: u64) -> Vec<u8> {
        if n <= 23 {
            vec![n as u8]
        } else if n <= 0xff {
            vec![0x18, n as u8]
        } else if n <= 0xffff {
            let b = (n as u16).to_be_bytes();
            vec![0x19, b[0], b[1]]
        } else if n <= 0xffff_ffff {
            let b = (n as u32).to_be_bytes();
            vec![0x1a, b[0], b[1], b[2], b[3]]
        } else {
            let b = n.to_be_bytes();
            vec![0x1b, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]
        }
    }

    /// Encode a negative integer in CBOR major type 1.
    fn cbor_neg(n: u64) -> Vec<u8> {
        // CBOR encodes -1 - n in major type 1.
        let mut v = cbor_uint(n);
        v[0] |= 0x20;
        v
    }

    /// Encode a definite-length byte string.
    fn cbor_bytes(b: &[u8]) -> Vec<u8> {
        let mut hdr = cbor_uint(b.len() as u64);
        hdr[0] |= 0x40;
        hdr.extend_from_slice(b);
        hdr
    }

    /// Encode a definite-length array header only.
    fn cbor_array_hdr(n: usize) -> Vec<u8> {
        let mut v = cbor_uint(n as u64);
        v[0] |= 0x80;
        v
    }

    /// Encode a definite-length map header only.
    fn cbor_map_hdr(n: usize) -> Vec<u8> {
        let mut v = cbor_uint(n as u64);
        v[0] |= 0xa0;
        v
    }

    /// CBOR null.
    const CBOR_NULL: u8 = 0xf6;

    /// CBOR true.
    const CBOR_TRUE: u8 = 0xf5;

    /// CBOR false.
    const CBOR_FALSE: u8 = 0xf4;

    /// CBOR break byte.
    const CBOR_BREAK: u8 = 0xff;

    /// Encode tag(n) using the minimal-length encoding.
    fn cbor_tag(n: u64) -> Vec<u8> {
        let mut v = cbor_uint(n);
        v[0] |= 0xc0;
        v
    }

    // -----------------------------------------------------------------------
    // Position tracking
    // -----------------------------------------------------------------------

    #[test]
    fn position_advances_with_reads() {
        let data = cbor_uint(42);
        let mut r = Reader::new(&data);
        assert_eq!(r.position(), 0);
        r.read_uint().unwrap();
        assert_eq!(r.position(), data.len());
    }

    #[test]
    fn slice_from_captures_bytes() {
        let mut data = cbor_bytes(b"hello");
        data.extend_from_slice(&cbor_bytes(b"world"));
        let mut r = Reader::new(&data);
        let start = r.position();
        r.read_bytes().unwrap();
        let slice = r.slice_from(start);
        assert_eq!(slice, &cbor_bytes(b"hello"));
    }

    // -----------------------------------------------------------------------
    // Probe methods (non-advancing)
    // -----------------------------------------------------------------------

    #[test]
    fn probe_array_len_definite() {
        let data = {
            let mut v = cbor_array_hdr(3);
            v.extend(cbor_uint(1));
            v.extend(cbor_uint(2));
            v.extend(cbor_uint(3));
            v
        };
        let mut r = Reader::new(&data);
        let before = r.position();
        assert_eq!(r.probe_array_len().unwrap(), Some(3));
        // Must not advance.
        assert_eq!(r.position(), before);
    }

    #[test]
    fn probe_array_len_indefinite() {
        // 0x9f = indefinite array open
        let data = [0x9f, 0x01, 0x02, CBOR_BREAK];
        let mut r = Reader::new(&data);
        let before = r.position();
        assert_eq!(r.probe_array_len().unwrap(), None);
        assert_eq!(r.position(), before);
    }

    #[test]
    fn probe_map_len_definite() {
        let data = {
            let mut v = cbor_map_hdr(1);
            v.extend(cbor_uint(0));
            v.extend(cbor_uint(99));
            v
        };
        let mut r = Reader::new(&data);
        assert_eq!(r.probe_map_len().unwrap(), Some(1));
        assert_eq!(r.position(), 0);
    }

    // -----------------------------------------------------------------------
    // read_uint / read_int
    // -----------------------------------------------------------------------

    #[test]
    fn read_uint_small() {
        let data = cbor_uint(23);
        let mut r = Reader::new(&data);
        assert_eq!(r.read_uint().unwrap(), 23);
    }

    #[test]
    fn read_uint_large() {
        let data = cbor_uint(u64::MAX);
        let mut r = Reader::new(&data);
        assert_eq!(r.read_uint().unwrap(), u64::MAX);
    }

    #[test]
    fn read_int_positive() {
        let data = cbor_uint(100);
        let mut r = Reader::new(&data);
        assert_eq!(r.read_int().unwrap(), 100_i128);
    }

    #[test]
    fn read_int_negative() {
        // -1 encodes as 0x20, -100 encodes as cbor_neg(99)
        let data = cbor_neg(99); // -1 - 99 = -100
        let mut r = Reader::new(&data);
        assert_eq!(r.read_int().unwrap(), -100_i128);
    }

    #[test]
    fn read_int_minus_one() {
        let data = [0x20u8]; // major 1, info 0 → -1
        let mut r = Reader::new(&data);
        assert_eq!(r.read_int().unwrap(), -1_i128);
    }

    // -----------------------------------------------------------------------
    // read_bigint
    // -----------------------------------------------------------------------

    #[test]
    fn read_bigint_small_uint() {
        let data = cbor_uint(42);
        let mut r = Reader::new(&data);
        assert_eq!(r.read_bigint().unwrap(), BigInt::from(42));
    }

    #[test]
    fn read_bigint_negative_int() {
        let data = cbor_neg(0); // -1
        let mut r = Reader::new(&data);
        assert_eq!(r.read_bigint().unwrap(), BigInt::from(-1i64));
    }

    #[test]
    fn read_bigint_tag2_positive() {
        // tag(2) + bytes([0x01, 0x00]) = 256
        let mut data = cbor_tag(2);
        data.extend(cbor_bytes(&[0x01, 0x00]));
        let mut r = Reader::new(&data);
        assert_eq!(r.read_bigint().unwrap(), BigInt::from(256u64));
    }

    #[test]
    fn read_bigint_tag3_negative() {
        // tag(3) + bytes([0x00]) = -1 - 0 = -1
        let mut data = cbor_tag(3);
        data.extend(cbor_bytes(&[0x00]));
        let mut r = Reader::new(&data);
        assert_eq!(r.read_bigint().unwrap(), BigInt::from(-1i64));
    }

    #[test]
    fn read_bigint_tag2_large() {
        // tag(2) + bytes representing 2^64
        // 2^64 = 0x10000000000000000 — 9 bytes big-endian: [0x01, 0x00..0x00]
        let bytes = {
            let mut v = vec![0x01u8];
            v.extend_from_slice(&[0x00; 8]);
            v
        };
        let mut data = cbor_tag(2);
        data.extend(cbor_bytes(&bytes));
        let mut r = Reader::new(&data);
        let expected = BigInt::from(1u64) << 64;
        assert_eq!(r.read_bigint().unwrap(), expected);
    }

    #[test]
    fn read_bigint_tag3_large() {
        // tag(3) + bytes([0x01, 0x00..0x00]) = -1 - 2^64 = -(2^64 + 1)
        let bytes = {
            let mut v = vec![0x01u8];
            v.extend_from_slice(&[0x00; 8]);
            v
        };
        let mut data = cbor_tag(3);
        data.extend(cbor_bytes(&bytes));
        let mut r = Reader::new(&data);
        // -(2^64) - 1 = -(2^64 + 1), the value encoded by tag(3) || bytes(0x01,0,...,0).
        let shifted: BigInt = BigInt::from(1u64) << 64u32;
        let expected: BigInt = -shifted - BigInt::from(1u64);
        assert_eq!(r.read_bigint().unwrap(), expected);
    }

    #[test]
    fn read_bigint_zero_tag2() {
        // tag(2) + bytes([]) = 0 (empty byte string)
        let mut data = cbor_tag(2);
        data.extend(cbor_bytes(&[]));
        let mut r = Reader::new(&data);
        assert_eq!(r.read_bigint().unwrap(), BigInt::from(0u64));
    }

    // -----------------------------------------------------------------------
    // read_rational
    // -----------------------------------------------------------------------

    /// Euclid on `(g*p, g*q)` takes the steps of `(p, q)`: the worst `Word64` reduced pair
    /// (`F93 / F92`) needs the same number of steps with a multi-kilobyte common factor, and
    /// that count is far below `MAX_WORD64_EUCLID_STEPS`.
    #[test]
    fn euclid_steps_do_not_depend_on_the_common_factor() {
        let f93 = BigInt::from(12_200_160_415_121_876_738u64);
        let f92 = BigInt::from(7_540_113_804_746_346_429u64);
        let (g0, steps0) = bounded_gcd(&f93, &f92, usize::MAX).unwrap();
        assert_eq!(g0, BigInt::from(1));
        assert!(steps0 <= 93, "{steps0}");
        let g = (BigInt::from(1) << 56_000u32) + 12_345;
        let (gg, steps) = bounded_gcd(&(&g * &f93), &(&g * &f92), usize::MAX).unwrap();
        assert_eq!(gg, g);
        assert_eq!(steps, steps0);
        assert!(steps < MAX_WORD64_EUCLID_STEPS);
        assert!(bounded_gcd(&(&g * &f93), &(&g * &f92), steps0 - 1).is_none());
    }

    /// `tag(30) [n, d]` of two positive bignums, read below decoder version 12 (`Integer`
    /// terms): whether it is accepted, and the big-remainder work (see
    /// [`count_remainder_work`]) it cost on this thread.
    fn bignum_rational_work(n: &num_bigint::BigUint, d: &num_bigint::BigUint) -> (bool, u64) {
        let mut data = cbor_tag(30);
        data.extend(cbor_array_hdr(2));
        for v in [n, d] {
            let b = v.to_bytes_be();
            data.extend(cbor_tag(2));
            data.push(0x59);
            data.extend(u16::try_from(b.len()).unwrap().to_be_bytes());
            data.extend(b);
        }
        let before = REMAINDER_WORK.with(std::cell::Cell::get);
        let accepted = Reader::new(&data).read_rational().is_ok();
        (accepted, REMAINDER_WORK.with(std::cell::Cell::get) - before)
    }

    /// `(F(n), F(n+1))` by fast doubling.
    fn fib_pair(n: u64) -> (num_bigint::BigUint, num_bigint::BigUint) {
        use num_bigint::BigUint;
        if n == 0 {
            return (BigUint::from(0u8), BigUint::from(1u8));
        }
        let (a, b) = fib_pair(n / 2);
        let c = &a * (&b * 2u8 - &a);
        let d = &a * &a + &b * &b;
        if n.is_multiple_of(2) {
            (c, d)
        } else {
            (d.clone(), c + d)
        }
    }

    /// Consecutive Fibonacci terms are Euclid's worst case (every quotient is 1), and their
    /// reduced form is nowhere near `Word64`. At transaction (7 KB) and block (40 KB) scale
    /// their big-remainder work is judged against the same-size accepted worst case,
    /// `g * F92 / g * F93` (92 big remainders as large as the Fibonacci ones): the step cap
    /// holds the Fibonacci pair to 128, a small multiple; an uncapped Euclid does one per bit
    /// of the terms. The work is counted, not timed, so host load cannot change it. Measured:
    /// 1.39x at both sizes (7,164,803 against 5,154,373 bit-steps at 7 KB); an uncapped
    /// Euclid is 438x at 7 KB.
    #[test]
    fn multi_kilobyte_fibonacci_ratio_work_is_capped_near_the_accepted_worst_case() {
        use num_bigint::BigUint;
        const MAX_RATIO: u64 = 2;
        let f93 = BigUint::from(12_200_160_415_121_876_738u64);
        let f92 = BigUint::from(7_540_113_804_746_346_429u64);
        for bytes in [7_000u32, 40_000] {
            let g = BigUint::from_bytes_be(
                &(0..bytes)
                    .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 | 1)
                    .collect::<Vec<u8>>(),
            );
            let (accepted, reference) = bignum_rational_work(&(&g * &f92), &(&g * &f93));
            assert!(
                accepted,
                "{bytes} B: g * F92 / g * F93 reduces to F92 / F93"
            );
            let (a, b) = fib_pair(u64::from(bytes) * 8 * 1_000 / 694);
            assert!(b.to_bytes_be().len() as u64 >= u64::from(bytes) - 8);
            let (fib_accepted, work) = bignum_rational_work(&b, &a);
            eprintln!("{bytes} B: Fibonacci pair {work} bit-steps, g * F92 / g * F93 {reference}");
            assert!(
                !fib_accepted,
                "{bytes} B: a Fibonacci pair does not reduce into Word64"
            );
            assert!(
                work <= reference * MAX_RATIO,
                "{bytes} B: the Fibonacci pair cost {work} bit-steps of big remainders, more \
                 than {MAX_RATIO}x the {reference} of the accepted same-size pair"
            );
        }
    }

    #[test]
    fn read_rational_tag30() {
        // tag(30) [3, 4] → 3/4
        let mut data = cbor_tag(30);
        data.extend(cbor_array_hdr(2));
        data.extend(cbor_uint(3));
        data.extend(cbor_uint(4));
        let mut r = Reader::new(&data);
        let rat = r.read_rational().unwrap();
        assert_eq!(rat.numerator, 3);
        assert_eq!(rat.denominator, 4);
    }

    #[test]
    fn read_rational_reduces_to_lowest_terms_860_4() {
        // A non-reduced on-wire pair must be reduced at decode (Haskell `%`).
        let cases = [
            ((9u64, 18u64), (1u64, 2u64)),
            ((2, 1000), (1, 500)),
            ((0, 5), (0, 1)), // 0 % d = 0/1
            ((7, 3), (7, 3)), // already reduced / improper — unchanged
            ((100, 100), (1, 1)),
        ];
        for ((n, d), (en, ed)) in cases {
            let mut data = cbor_tag(30);
            data.extend(cbor_array_hdr(2));
            data.extend(cbor_uint(n));
            data.extend(cbor_uint(d));
            let mut r = Reader::new(&data);
            let rat = r.read_rational().unwrap();
            assert_eq!((rat.numerator, rat.denominator), (en, ed), "{n}/{d}");
        }
    }

    #[test]
    fn read_rational_zero_denominator_rejected() {
        let mut data = cbor_tag(30);
        data.extend(cbor_array_hdr(2));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(0));
        let mut r = Reader::new(&data);
        assert!(r.read_rational().is_err());
    }

    #[test]
    fn read_rational_wrong_tag_rejected() {
        // tag(29) instead of 30
        let mut data = cbor_tag(29);
        data.extend(cbor_array_hdr(2));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(2));
        let mut r = Reader::new(&data);
        assert!(r.read_rational().is_err());
    }

    // -----------------------------------------------------------------------
    // read_bool / read_null
    // -----------------------------------------------------------------------

    #[test]
    fn read_bool_true() {
        let mut r = Reader::new(&[CBOR_TRUE]);
        assert!(r.read_bool().unwrap());
    }

    #[test]
    fn read_bool_false() {
        let mut r = Reader::new(&[CBOR_FALSE]);
        assert!(!r.read_bool().unwrap());
    }

    #[test]
    fn read_null_ok() {
        let mut r = Reader::new(&[CBOR_NULL]);
        r.read_null().unwrap();
    }

    #[test]
    fn read_null_wrong_type_rejected() {
        let data = cbor_uint(0);
        let mut r = Reader::new(&data);
        assert!(r.read_null().is_err());
    }

    // -----------------------------------------------------------------------
    // expect_tag
    // -----------------------------------------------------------------------

    #[test]
    fn expect_tag_correct() {
        let data = cbor_tag(24);
        let mut r = Reader::new(&data);
        r.expect_tag(24).unwrap();
    }

    #[test]
    fn expect_tag_wrong() {
        let data = cbor_tag(24);
        let mut r = Reader::new(&data);
        assert!(r.expect_tag(42).is_err());
    }

    // -----------------------------------------------------------------------
    // read_bytes / read_bytes_owned / read_indef_bytes
    // -----------------------------------------------------------------------

    #[test]
    fn read_bytes_ok() {
        let payload = b"cardano";
        let data = cbor_bytes(payload);
        let mut r = Reader::new(&data);
        assert_eq!(r.read_bytes().unwrap(), payload);
    }

    #[test]
    fn read_bytes_zero_length() {
        let data = cbor_bytes(&[]);
        let mut r = Reader::new(&data);
        let empty: &[u8] = &[];
        assert_eq!(r.read_bytes().unwrap(), empty);
    }

    #[test]
    fn read_indef_bytes_two_chunks() {
        // 0x5f = indefinite bytes; then two chunks; 0xff = break
        let mut data = vec![0x5f];
        data.extend(cbor_bytes(b"foo"));
        data.extend(cbor_bytes(b"bar"));
        data.push(CBOR_BREAK);
        let mut r = Reader::new(&data);
        let out = r.read_indef_bytes().unwrap();
        assert_eq!(out, b"foobar");
    }

    #[test]
    fn read_indef_bytes_empty() {
        // 0x5f 0xff = indefinite bytes with no chunks
        let data = [0x5f, CBOR_BREAK];
        let mut r = Reader::new(&data);
        let out: Vec<u8> = r.read_indef_bytes().unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn read_indef_bytes_single_chunk() {
        let mut data = vec![0x5f];
        data.extend(cbor_bytes(b"hello"));
        data.push(CBOR_BREAK);
        let mut r = Reader::new(&data);
        let out = r.read_indef_bytes().unwrap();
        assert_eq!(out, b"hello");
    }

    #[test]
    fn read_indef_bytes_falls_back_to_definite() {
        // A definite byte string passed to read_indef_bytes should still work.
        let data = cbor_bytes(b"test");
        let mut r = Reader::new(&data);
        let out = r.read_indef_bytes().unwrap();
        assert_eq!(out, b"test");
    }

    #[test]
    fn read_bytes_owned_definite() {
        let data = cbor_bytes(b"owned");
        let mut r = Reader::new(&data);
        let out = r.read_bytes_owned().unwrap();
        assert_eq!(out, b"owned");
    }

    #[test]
    fn read_bytes_owned_indef() {
        let mut data = vec![0x5f];
        data.extend(cbor_bytes(b"a"));
        data.extend(cbor_bytes(b"b"));
        data.push(CBOR_BREAK);
        let mut r = Reader::new(&data);
        let out = r.read_bytes_owned().unwrap();
        assert_eq!(out, b"ab");
    }

    // -----------------------------------------------------------------------
    // read_set — tag-258 awareness
    // -----------------------------------------------------------------------

    #[test]
    fn read_set_untagged() {
        // Plain array [1, 2, 3]
        let mut data = cbor_array_hdr(3);
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(2));
        data.extend(cbor_uint(3));
        let mut r = Reader::new(&data);
        let set = r.read_set(|rr| rr.read_uint()).unwrap();
        assert_eq!(set, vec![1, 2, 3]);
    }

    #[test]
    fn read_set_tagged_258() {
        // tag(258) [10, 20]
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(2));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(20));
        let mut r = Reader::new(&data);
        let set = r.read_set(|rr| rr.read_uint()).unwrap();
        assert_eq!(set, vec![10, 20]);
    }

    /// cborg's `decodeTag` / `decodeTag64` read tag 258 from any head width
    /// (`tryConsumeTag`: `d9` 2 bytes, `da` 4 bytes, `db` 8 bytes, no canonicity check), and
    /// `allowTag setTag` compares the VALUE. Both set readers accept every width.
    #[test]
    fn read_set_accepts_tag_258_at_every_head_width() {
        let heads: [&[u8]; 3] = [
            &[0xd9, 0x01, 0x02],
            &[0xda, 0x00, 0x00, 0x01, 0x02],
            &[0xdb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02],
        ];
        for head in heads {
            let mut data = head.to_vec();
            data.extend(cbor_array_hdr(2));
            data.extend(cbor_uint(10));
            data.extend(cbor_uint(20));
            let mut r = Reader::new(&data);
            assert_eq!(r.read_set(|rr| rr.read_uint()).unwrap(), vec![10, 20]);
            assert_eq!(r.position(), data.len());
            let mut r = Reader::new(&data);
            assert_eq!(
                r.read_set_strict(|rr| rr.read_uint()).unwrap(),
                vec![10, 20]
            );
            assert_eq!(r.position(), data.len());
        }
        // A wide head of any OTHER tag value is still not a set tag.
        let mut data = vec![0xda, 0x00, 0x00, 0x01, 0x03];
        data.extend(cbor_array_hdr(0));
        assert!(Reader::new(&data).read_set(|rr| rr.read_uint()).is_err());
        assert!(Reader::new(&data)
            .read_set_strict(|rr| rr.read_uint())
            .is_err());
    }

    /// cborg's `decodeInteger` reads a bignum from the one-byte heads `c2` / `c3` only
    /// (`tryConsumeInteger`); any wider head of tag 2 or 3 is refused by both bignum readers.
    #[test]
    fn bignum_readers_refuse_a_wide_tag_head() {
        for head in [
            &[0xd8, 0x02][..],
            &[0xd9, 0x00, 0x02],
            &[0xda, 0x00, 0x00, 0x00, 0x02],
            &[0xdb, 0, 0, 0, 0, 0, 0, 0, 0x02],
            &[0xd8, 0x03],
        ] {
            let mut data = head.to_vec();
            data.extend(cbor_bytes(&[0x05]));
            assert!(Reader::new(&data).read_bigint().is_err(), "{head:02x?}");
            assert!(
                Reader::new(&data).read_bounded_plutus_bigint().is_err(),
                "{head:02x?}"
            );
        }
        for (head, value) in [(0xc2u8, 5), (0xc3, -6)] {
            let data = [head, 0x41, 0x05];
            assert_eq!(
                Reader::new(&data).read_bigint().unwrap(),
                BigInt::from(value)
            );
            assert_eq!(
                Reader::new(&data).read_bounded_plutus_bigint().unwrap(),
                BigInt::from(value)
            );
        }
    }

    /// `decodeRationalWithTag` = `assertTag 30` = `decodeTagMaybe` (any head width).
    #[test]
    fn read_rational_accepts_a_wide_tag_30_head() {
        for head in [
            &[0xd8, 0x1e][..],
            &[0xd9, 0x00, 0x1e],
            &[0xda, 0, 0, 0, 0x1e],
        ] {
            let mut data = head.to_vec();
            data.extend(cbor_array_hdr(2));
            data.extend(cbor_uint(1));
            data.extend(cbor_uint(2));
            let r = Reader::new(&data).read_rational().unwrap();
            assert_eq!((r.numerator, r.denominator), (1, 2), "{head:02x?}");
        }
    }

    /// `decodeSet` permits the set tag only from decoder version 9 (`Decoder.hs` L931-952).
    #[test]
    fn read_set_refuses_tag_258_below_decoder_version_9() {
        let mut data = TAG_258_HEADER.to_vec();
        data.extend([0x81, 0x0a]);
        for version in 2..9u8 {
            let lenient = Reader::new(&data)
                .with_decoder_version(version)
                .read_set(|rr| rr.read_uint());
            assert!(lenient.is_err(), "read_set at version {version}");
            let strict = Reader::new(&data)
                .with_decoder_version(version)
                .read_set_strict(|rr| rr.read_uint());
            assert!(strict.is_err(), "read_set_strict at version {version}");
            // the untagged twin decodes
            let plain = [0x81, 0x0a];
            assert_eq!(
                Reader::new(&plain)
                    .with_decoder_version(version)
                    .read_set(|rr| rr.read_uint())
                    .unwrap(),
                vec![10]
            );
        }
        for version in [9u8, 12] {
            assert_eq!(
                Reader::new(&data)
                    .with_decoder_version(version)
                    .read_set(|rr| rr.read_uint())
                    .unwrap(),
                vec![10]
            );
        }
    }

    #[test]
    fn read_set_tagged_258_empty() {
        // tag(258) []
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(0));
        let mut r = Reader::new(&data);
        let set: Vec<u64> = r.read_set(|rr| rr.read_uint()).unwrap();
        assert!(set.is_empty());
    }

    #[test]
    fn read_set_position_after_tagged() {
        // After reading a tagged set, position should be past all bytes.
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(1));
        data.extend(cbor_uint(99));
        let total = data.len();
        let mut r = Reader::new(&data);
        r.read_set(|rr| rr.read_uint()).unwrap();
        assert_eq!(r.position(), total);
    }

    // -----------------------------------------------------------------------
    // read_set_strict — Conway PV9+ duplicate rejection
    // -----------------------------------------------------------------------

    #[test]
    fn read_set_strict_rejects_duplicate_untagged() {
        // Plain array [1, 1] — duplicate element must hard-fail at PV9+.
        let mut data = cbor_array_hdr(2);
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(1));
        let mut r = Reader::new(&data);
        let res = r.read_set_strict(|rr| rr.read_uint());
        assert!(res.is_err(), "duplicate in untagged set must be rejected");
    }

    #[test]
    fn read_set_strict_rejects_duplicate_tagged() {
        // tag(258) [1, 1] — duplicate element must hard-fail at PV9+.
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(2));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(1));
        let mut r = Reader::new(&data);
        let res = r.read_set_strict(|rr| rr.read_uint());
        assert!(res.is_err(), "duplicate in tag-258 set must be rejected");
    }

    #[test]
    fn read_set_strict_accepts_unique() {
        // tag(258) [1, 2, 3] — all distinct, decodes Ok, preserves wire order.
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(3));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(2));
        data.extend(cbor_uint(3));
        let mut r = Reader::new(&data);
        let set = r.read_set_strict(|rr| rr.read_uint()).unwrap();
        assert_eq!(set, vec![1, 2, 3]);
    }

    #[test]
    fn read_set_strict_accepts_unique_untagged() {
        // Plain array [3, 1, 2] — distinct, order preserved (never reordered).
        let mut data = cbor_array_hdr(3);
        data.extend(cbor_uint(3));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(2));
        let mut r = Reader::new(&data);
        let set = r.read_set_strict(|rr| rr.read_uint()).unwrap();
        assert_eq!(set, vec![3, 1, 2]);
    }

    #[test]
    fn read_set_strict_empty() {
        // tag(258) [] — empty set decodes Ok.
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(0));
        let mut r = Reader::new(&data);
        let set: Vec<u64> = r.read_set_strict(|rr| rr.read_uint()).unwrap();
        assert!(set.is_empty());
    }

    #[test]
    fn read_set_strict_position_after_tagged() {
        // After a successful strict read, position must be past all bytes.
        let mut data = TAG_258_HEADER.to_vec();
        data.extend(cbor_array_hdr(2));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(20));
        let total = data.len();
        let mut r = Reader::new(&data);
        r.read_set_strict(|rr| rr.read_uint()).unwrap();
        assert_eq!(r.position(), total);
    }

    #[test]
    fn read_set_strict_indefinite_rejects_duplicate() {
        // Indefinite array [_ 5, 5] — duplicate must hard-fail.
        let mut data = vec![0x9f]; // indefinite array open
        data.extend(cbor_uint(5));
        data.extend(cbor_uint(5));
        data.push(CBOR_BREAK);
        let mut r = Reader::new(&data);
        let res = r.read_set_strict(|rr| rr.read_uint());
        assert!(res.is_err(), "duplicate in indefinite set must be rejected");
    }

    #[test]
    fn read_set_strict_indefinite_accepts_unique() {
        // Indefinite array [_ 5, 6] — distinct, decodes Ok, break consumed.
        let mut data = vec![0x9f]; // indefinite array open
        data.extend(cbor_uint(5));
        data.extend(cbor_uint(6));
        data.push(CBOR_BREAK);
        let total = data.len();
        let mut r = Reader::new(&data);
        let set = r.read_set_strict(|rr| rr.read_uint()).unwrap();
        assert_eq!(set, vec![5, 6]);
        assert_eq!(r.position(), total);
    }

    // -----------------------------------------------------------------------
    // read_array — definite and indefinite
    // -----------------------------------------------------------------------

    #[test]
    fn read_array_definite() {
        let mut data = cbor_array_hdr(2);
        data.extend(cbor_uint(7));
        data.extend(cbor_uint(8));
        let mut r = Reader::new(&data);
        let arr = r.read_array(|rr| rr.read_uint()).unwrap();
        assert_eq!(arr, vec![7, 8]);
    }

    #[test]
    fn read_array_indefinite() {
        let mut data = vec![0x9f]; // indefinite array
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(2));
        data.push(CBOR_BREAK);
        let mut r = Reader::new(&data);
        let arr = r.read_array(|rr| rr.read_uint()).unwrap();
        assert_eq!(arr, vec![1, 2]);
    }

    #[test]
    fn read_array_empty() {
        let data = cbor_array_hdr(0);
        let mut r = Reader::new(&data);
        let arr: Vec<u64> = r.read_array(|rr| rr.read_uint()).unwrap();
        assert!(arr.is_empty());
    }

    // -----------------------------------------------------------------------
    // read_map — definite and indefinite
    // -----------------------------------------------------------------------

    #[test]
    fn read_map_definite() {
        let mut data = cbor_map_hdr(2);
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(100));
        data.extend(cbor_uint(2));
        data.extend(cbor_uint(200));
        let mut r = Reader::new(&data);
        let m = r
            .read_map(|rr| rr.read_uint(), |rr| rr.read_uint())
            .unwrap();
        assert_eq!(m, vec![(1, 100), (2, 200)]);
    }

    #[test]
    fn read_map_indefinite() {
        // 0xbf = indefinite map
        let mut data = vec![0xbf];
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(99));
        data.push(CBOR_BREAK);
        let mut r = Reader::new(&data);
        let m = r
            .read_map(|rr| rr.read_uint(), |rr| rr.read_uint())
            .unwrap();
        assert_eq!(m, vec![(10, 99)]);
    }

    // -----------------------------------------------------------------------
    // skip
    // -----------------------------------------------------------------------

    #[test]
    fn skip_uint() {
        let mut data = cbor_uint(12345);
        let skipped_len = data.len();
        data.extend(cbor_uint(42)); // sentinel
        let mut r = Reader::new(&data);
        r.skip().unwrap();
        assert_eq!(r.position(), skipped_len);
        // Sentinel should be readable.
        assert_eq!(r.read_uint().unwrap(), 42);
    }

    #[test]
    fn skip_nested_array() {
        // [[1, 2], 3]
        let mut inner = cbor_array_hdr(2);
        inner.extend(cbor_uint(1));
        inner.extend(cbor_uint(2));
        let mut data = cbor_array_hdr(2);
        data.extend(&inner);
        data.extend(cbor_uint(3));
        let mut r = Reader::new(&data);
        r.skip().unwrap(); // skip the whole outer array
        assert_eq!(r.position(), data.len());
    }

    #[test]
    fn skip_tagged_value() {
        // tag(24) bytes([0xab, 0xcd])
        let mut data = cbor_tag(24);
        data.extend(cbor_bytes(&[0xab, 0xcd]));
        let total = data.len();
        let mut r = Reader::new(&data);
        r.skip().unwrap();
        assert_eq!(r.position(), total);
    }

    // -----------------------------------------------------------------------
    // read_embedded_cbor_bytes
    // -----------------------------------------------------------------------

    #[test]
    fn read_embedded_cbor_bytes_ok() {
        // tag(24) + bytes([0x01]) — inner CBOR is just uint(1)
        let inner_cbor = [0x01u8];
        let mut data = cbor_tag(24);
        data.extend(cbor_bytes(&inner_cbor));
        let mut r = Reader::new(&data);
        let result = r.read_embedded_cbor_bytes().unwrap();
        assert_eq!(&*result, &inner_cbor[..]);
    }

    // -----------------------------------------------------------------------
    // Bounded integer decoding (overflow safety)
    // -----------------------------------------------------------------------

    #[test]
    fn read_bigint_u64_max_via_tag2() {
        // tag(2) + bytes(big-endian u64::MAX) — should decode fine as BigInt
        let bytes = u64::MAX.to_be_bytes();
        let mut data = cbor_tag(2);
        data.extend(cbor_bytes(&bytes));
        let mut r = Reader::new(&data);
        let result = r.read_bigint().unwrap();
        assert_eq!(result, BigInt::from(u64::MAX));
    }

    // -----------------------------------------------------------------------
    // Multiple sequential reads — position consistency
    // -----------------------------------------------------------------------

    #[test]
    fn sequential_reads_correct_position() {
        let mut data = cbor_uint(1);
        data.extend(cbor_uint(2));
        data.extend(cbor_bytes(b"x"));
        let mut r = Reader::new(&data);
        let p0 = r.position();
        r.read_uint().unwrap();
        let p1 = r.position();
        r.read_uint().unwrap();
        let p2 = r.position();
        r.read_bytes().unwrap();
        let p3 = r.position();
        assert!(p0 < p1);
        assert!(p1 < p2);
        assert!(p2 < p3);
        assert_eq!(p3, data.len());
    }

    // -----------------------------------------------------------------------
    // for_each_field_entry — SparseKeyed dup-field-key reject (#31-D)
    // -----------------------------------------------------------------------

    #[test]
    fn for_each_field_entry_unique_keys_ok_wire_order() {
        // { 0 => 10, 2 => 12, 1 => 11 } — non-sorted to assert wire order.
        let mut data = cbor_map_hdr(3);
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(2));
        data.extend(cbor_uint(12));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(11));
        let mut r = Reader::new(&data);
        let mut seen = Vec::new();
        r.for_each_field_entry(|r, key| {
            let v = r.read_uint()?;
            seen.push((key, v));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, vec![(0, 10), (2, 12), (1, 11)]);
    }

    #[test]
    fn for_each_field_entry_empty_ok() {
        let data = cbor_map_hdr(0);
        let mut r = Reader::new(&data);
        let mut count = 0;
        r.for_each_field_entry(|_r, _key| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn for_each_field_entry_duplicate_key_err() {
        // { 0 => 10, 1 => 11, 1 => 12 } — second key 1 must abort.
        let mut data = cbor_map_hdr(3);
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(11));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(12));
        let mut r = Reader::new(&data);
        let res = r.for_each_field_entry(|r, _key| {
            r.read_uint()?;
            Ok(())
        });
        assert!(matches!(res, Err(SerializationError::CborDecode(_))));
    }

    #[test]
    fn for_each_field_entry_indefinite_unique_ok() {
        // 0xbf { 0 => 10, 1 => 11 } 0xff
        let mut data = vec![0xbf];
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(1));
        data.extend(cbor_uint(11));
        data.push(0xff);
        let mut r = Reader::new(&data);
        let mut keys = Vec::new();
        r.for_each_field_entry(|r, key| {
            r.read_uint()?;
            keys.push(key);
            Ok(())
        })
        .unwrap();
        assert_eq!(keys, vec![0, 1]);
    }

    #[test]
    fn for_each_field_entry_indefinite_duplicate_key_err() {
        // 0xbf { 0 => 10, 0 => 11 } 0xff — dup key 0 must abort.
        let mut data = vec![0xbf];
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(0));
        data.extend(cbor_uint(11));
        data.push(0xff);
        let mut r = Reader::new(&data);
        let res = r.for_each_field_entry(|r, _key| {
            r.read_uint()?;
            Ok(())
        });
        assert!(matches!(res, Err(SerializationError::CborDecode(_))));
    }

    /// `{ 7 => 10, 7 => 11 }`, definite or indefinite.
    fn repeated_key_map(indefinite: bool) -> Vec<u8> {
        let mut data = if indefinite {
            vec![0xbf]
        } else {
            cbor_map_hdr(2)
        };
        for v in [10, 11] {
            data.extend(cbor_uint(7));
            data.extend(cbor_uint(v));
        }
        if indefinite {
            data.push(0xff);
        }
        data
    }

    /// `decodeMapByKey` (`Decoder.hs` L799-820): decoder version 9 is the exact boundary. Below
    /// it a repeated key keeps the last value (`Map.fromList`), at and above it the map is
    /// refused ("Final number of elements ... does not match the total count").
    #[test]
    fn read_decode_map_duplicate_key_boundary_is_decoder_version_9() {
        for indefinite in [false, true] {
            let data = repeated_key_map(indefinite);
            for version in [2u8, 3, 4, 5, 7, 8] {
                let mut r = Reader::new(&data).with_decoder_version(version);
                let m = r
                    .read_decode_map(|r| r.read_uint(), |r| r.read_uint())
                    .unwrap_or_else(|e| panic!("version {version} indef={indefinite}: {e}"));
                assert_eq!(
                    m.get(&7),
                    Some(&11),
                    "version {version}: the last value wins"
                );
                assert_eq!(m.len(), 1);
            }
            for version in [9u8, 10, 11, 12, 13] {
                let mut r = Reader::new(&data).with_decoder_version(version);
                let err = r
                    .read_decode_map(|r| r.read_uint(), |r| r.read_uint())
                    .expect_err("a repeated key is refused from decoder version 9")
                    .to_string();
                assert!(
                    err.contains("Final number of elements: 1 does not match the total count that was decoded: 2"),
                    "version {version}: {err}"
                );
            }
        }
    }

    /// Distinct keys decode at every version, and an empty map is fine.
    #[test]
    fn read_decode_map_distinct_keys_and_empty_map_decode() {
        let mut data = cbor_map_hdr(2);
        for k in [1, 2] {
            data.extend(cbor_uint(k));
            data.extend(cbor_uint(k * 10));
        }
        for version in [2u8, 8, 9, 12] {
            let mut r = Reader::new(&data).with_decoder_version(version);
            let m = r
                .read_decode_map(|r| r.read_uint(), |r| r.read_uint())
                .unwrap();
            assert_eq!(m.len(), 2, "version {version}");
            let mut r = Reader::new(&[0xa0]).with_decoder_version(version);
            assert!(r
                .read_decode_map(|r| r.read_uint(), |r| r.read_uint())
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn for_each_map_entry_duplicate_key_still_ok_lenient() {
        // Guard: for_each_map_entry stays LENIENT (last-wins). The same dup
        // payload that for_each_field_entry rejects must NOT error here, so
        // the canonical lenient maps (metadata, Metadatum::Map, aux IntMap)
        // keep accepting Haskell-accepted duplicates.
        let mut data = cbor_map_hdr(2);
        data.extend(cbor_uint(7));
        data.extend(cbor_uint(10));
        data.extend(cbor_uint(7));
        data.extend(cbor_uint(11));
        let mut r = Reader::new(&data);
        let mut last = 0;
        r.for_each_map_entry(|r| {
            let _k = r.read_uint()?;
            last = r.read_uint()?;
            Ok(())
        })
        .unwrap();
        assert_eq!(last, 11);
    }

    /// `decodeBytes` (`Decoder.hs:358-363`): a chunked byte string is read only from decoder
    /// version 12, and the chunks are concatenated in wire order.
    #[test]
    fn read_bytes_vec_is_gated_at_version_12() {
        let chunked = [0x5f, 0x42, 0x01, 0x02, 0x41, 0x03, 0xff];
        for version in [2u8, 5, 7, 9, 11] {
            let mut r = Reader::new(&chunked).with_decoder_version(version);
            assert!(
                r.read_bytes_vec().is_err(),
                "a chunked byte string must be refused at decoder version {version}"
            );
        }
        for version in [12u8, 13] {
            let mut r = Reader::new(&chunked).with_decoder_version(version);
            assert_eq!(r.read_bytes_vec().unwrap(), vec![1, 2, 3]);
        }
        // A definite string is read at every version, `read_bytes_owned` included.
        let definite = [0x43, 0x01, 0x02, 0x03];
        for version in [2u8, 9, 12] {
            let mut r = Reader::new(&definite).with_decoder_version(version);
            assert_eq!(r.read_bytes_vec().unwrap(), vec![1, 2, 3]);
        }
    }

    /// The ungated `read_bytes_owned` is for the fields whose Haskell decoder is NOT
    /// `decodeBytes` (the metadatum, the bignum mantissa). Every other caller in `src/`
    /// must use the version-gated `read_bytes_vec`, so a new production call site fails here and
    /// has to be justified. The allowlist is EXACT call sites (file plus enclosing function), so
    /// a second use inside an allowed file is caught too.
    #[test]
    fn read_bytes_owned_is_not_used_for_a_gated_field() {
        // (file under src/, enclosing fn): why the ungated reader is right there.
        let allowed: &[(&str, &str)] = &[
            // `decodeMetadatum` takes a chunked byte string at every version.
            ("decode/helpers.rs", "read_metadatum"),
            // The auxiliary-data Plutus list, gated by its own era check.
            ("decode/era_alonzo.rs", "read_aux_plutus_list"),
            // `read_bigint`'s bignum mantissa: a tag-2/3 payload, not a `ByteString`.
            ("decode/reader.rs", "read_bigint"),
        ];

        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);

        let mut found: std::collections::BTreeSet<(String, String)> = Default::default();
        for path in files {
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap();
            // Production code is everything before the file's `#[cfg(test)] mod`.
            let production = match text.find("#[cfg(test)]\nmod ") {
                Some(i) => &text[..i],
                None => &text[..],
            };
            let mut current = String::new();
            for line in production.lines() {
                let t = line.trim_start();
                if let Some(pos) = t.find("fn ") {
                    let head = &t[..pos];
                    if head.is_empty()
                        || head.ends_with("pub ")
                        || head.contains("pub(")
                        || head.ends_with("async ")
                    {
                        let name: String = t[pos + 3..]
                            .chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '_')
                            .collect();
                        if !name.is_empty() {
                            current = name;
                        }
                    }
                }
                if !t.starts_with("//") && line.contains(".read_bytes_owned(") {
                    found.insert((rel.clone(), current.clone()));
                }
            }
        }
        let expected: std::collections::BTreeSet<(String, String)> = allowed
            .iter()
            .map(|(f, n)| (f.to_string(), n.to_string()))
            .collect();
        assert_eq!(
            found, expected,
            "production call sites of the ungated `read_bytes_owned` differ from the allowlist; \
             a field read at a decoder version must use `read_bytes_vec`"
        );
    }
}
