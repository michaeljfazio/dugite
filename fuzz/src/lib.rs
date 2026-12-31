//! Shared structured generators for the encode-first fuzz targets.
//!
//! ## Why these exist (issue #974)
//!
//! Every one of the harness's original 53 targets took `|data: &[u8]|`. That
//! makes every encoder test **decode-first**: the fuzzer must synthesise bytes
//! `decode_transaction` accepts before `encode_transaction` runs at all. So the
//! reachable encoder surface is bounded by what a byte mutator can invent.
//!
//! In practice the deep, optional, rarely-populated fields are unreachable. To
//! exercise #951 a mutator must build a valid transaction body carrying an
//! `update` field holding a `ProtocolParamUpdate` with key 26 populated with a
//! ten-element `drep_voting_thresholds`. To exercise #948 it must build a valid
//! `vote_delegation` certificate. Starting from a corpus of real blocks — none
//! of which contain either — the probability is not small, it is zero.
//!
//! That is the mechanical reason the whole v2.4.1-v2.4.5 encoder wave went
//! undetected by a nightly job running the entire time.
//!
//! These generators invert the direction: build the structure, encode it, then
//! require the decoder to reproduce it.
//!
//! ## Deliberate bias
//!
//! A uniform `#[derive(Arbitrary)]` would spend its entropy on the wide middle
//! of each field's range and essentially never land on a boundary. Every
//! generator here is biased toward the shapes with a bug history:
//!
//! - collection sizes straddling the `encodeMap` / `variableListLenEncoding`
//!   threshold at 23/24 and the CBOR header-width change at 255/256 (#930,
//!   #938)
//! - integers straddling the Word64 boundary that #952 turned on: `2^64 - 1`,
//!   `2^64`, `2^64 + 1`, `i128::MAX`
//! - every `ProtocolParamUpdate` key 0-37 populated at once (#951 lived in key
//!   26; key 15/17 semantics were #919)
//! - all 19 certificate variants, all 7 `GovAction` variants, all 3 `Voter`
//!   discriminators across both credential types (#948, #932, #940)
//! - populated witness sets including bootstrap witnesses (#939)
//!
//! ## Standing caveat
//!
//! A same-process round-trip is necessary but NOT sufficient: a wrong shape
//! shared by encoder AND decoder round-trips perfectly. #951 was caught only
//! because the two disagreed. This raises reachability; Haskell-derived
//! fixtures remain the oracle.

pub mod handshake;
pub mod leios;
pub mod local_protocols;
/// Node modules compiled directly into this crate — see `node::n2c_query`.
pub mod node;
pub mod peer;

/// The types of `ledger_peers` that the query encoder uses.
#[path = "../../crates/dugite-node/src/ledger_peers/pools.rs"]
pub mod ledger_peers;

use arbitrary::{Arbitrary, Unstructured};
use dugite_primitives::address::{
    Address, BaseAddress, ByronAddress, EnterpriseAddress, PointerAddress,
};
use dugite_primitives::credentials::{Credential, Pointer};
use dugite_primitives::dijkstra_params::DijkstraParamUpdate;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash, Hash28, Hash32, PolicyId};
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::*;
use dugite_primitives::value::{AssetName, Lovelace, MultiAsset, Value};
use std::collections::BTreeMap;
use std::num::NonZeroU32;

/// Entropy-stream wrapper with Cardano-shaped, boundary-biased draws.
///
/// Never fails: when the stream runs dry, `Unstructured` returns zeros/defaults
/// and generation continues. A fuzz generator that could return `Err` would
/// turn every short input into a silent skip, which is the failure shape this
/// whole work stream exists to remove.
/// Which era's `protocol_param_update` key set to generate for.
///
/// Issue #1013: dugite's decoder became era-gated (it used to accept a
/// single "union of pre-Conway keys" / "union of Conway+Dijkstra keys" and
/// silently skip anything outside even that), so a generator that ignores
/// sub-era differences now produces bytes its own target decoder legitimately
/// rejects — a permanent false positive, not a finding. Every valid key
/// range below is oracle-verified against `IntersectMBO/cardano-ledger` at
/// pinned commit `4849c13d6f70e5ab46add9af6e0ec5c537b61f69` (see
/// `read_protocol_param_update` / `read_pre_conway_protocol_param_update` in
/// `dugite-serialization` for the full per-key citation).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PpuShape {
    /// Shelley/Allegra/Mary: keys 0-16, no gaps (`eraPParams = shelleyPParams`
    /// verbatim for all three).
    ShelleyFamily,
    /// Alonzo: keys 0-14, 16-24. Gap: 15 (`min_utxo_value`, replaced by
    /// `coinsPerUTxOWord` at key 17). KEEPS `d`(12)/`extra_entropy`(13),
    /// unlike Babbage.
    Alonzo,
    /// Babbage: keys 0-11, 14, 16-24. Gaps: 12, 13, 15 (`d`, `extra_entropy`,
    /// `min_utxo_value` all `notSupportedInThisEraL`).
    Babbage,
    /// Conway: keys 0-11, 16-33. Gaps: 12, 13, 14, 15 (same four as Dijkstra
    /// — `ppGovProtocolVersion { ppUpdate = Nothing }`).
    Conway,
    /// Dijkstra: keys 0-11, 16-37 (dugite-supported subset — upstream also
    /// defines 38/39, `ProtocolParamUpdate` has no fields for them yet).
    /// Same four gaps as Conway.
    Dijkstra,
}

impl PpuShape {
    /// The era to decode a `Self`-shaped PPU's wire bytes as.
    pub fn era(self) -> Era {
        match self {
            // Any of Shelley/Allegra/Mary decodes an identical key set —
            // Shelley is the representative choice.
            PpuShape::ShelleyFamily => Era::Shelley,
            PpuShape::Alonzo => Era::Alonzo,
            PpuShape::Babbage => Era::Babbage,
            PpuShape::Conway => Era::Conway,
            PpuShape::Dijkstra => Era::Dijkstra,
        }
    }

    /// The `PpuShape` whose key set matches `era` exactly, for callers that
    /// know a concrete pre-Conway `Era` (e.g. [`Gen::update_proposal`], which
    /// generates for the SAME era the enclosing transaction body claims).
    pub fn for_era(era: Era) -> PpuShape {
        match era {
            Era::Byron | Era::Shelley | Era::Allegra | Era::Mary => PpuShape::ShelleyFamily,
            Era::Alonzo => PpuShape::Alonzo,
            Era::Babbage => PpuShape::Babbage,
            Era::Conway => PpuShape::Conway,
            Era::Dijkstra => PpuShape::Dijkstra,
        }
    }
}

pub struct Gen<'a> {
    u: Unstructured<'a>,
}

impl<'a> Gen<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Gen {
            u: Unstructured::new(data),
        }
    }

    pub fn byte(&mut self) -> u8 {
        u8::arbitrary(&mut self.u).unwrap_or(0)
    }

    pub fn bool(&mut self) -> bool {
        self.byte() & 1 == 1
    }

    /// True with probability ~`n`/255. Used to decide whether an optional
    /// field is populated; biased high so deep fields are actually reached.
    pub fn chance(&mut self, n: u8) -> bool {
        self.byte() < n
    }

    pub fn u64(&mut self) -> u64 {
        u64::arbitrary(&mut self.u).unwrap_or(0)
    }

    pub fn u32(&mut self) -> u32 {
        u32::arbitrary(&mut self.u).unwrap_or(0)
    }

    /// A signed 64-bit draw over the full range: negative values and values at or
    /// above 2^32 are what a native script's `RequireMOf` threshold (`Int`) can hold.
    pub fn i64(&mut self) -> i64 {
        i64::arbitrary(&mut self.u).unwrap_or(0)
    }

    /// Pick one of `n` alternatives, uniformly over the byte range.
    pub fn choice(&mut self, n: u8) -> u8 {
        self.byte() % n.max(1)
    }

    /// A collection length biased onto the CBOR framing boundaries.
    ///
    /// `encodeMap` / `variableListLenEncoding` switch from a definite header to
    /// the indefinite `0xbf`/`0x9f` … `0xff` form above 23 entries, and the
    /// definite header itself widens at 256. Both boundaries have a bug
    /// history: #930 (a 1-byte over-count at >=256 entries produced a false
    /// `OutputValueTooLarge` reject) and #938.
    ///
    /// `cap` bounds the cost — 256-element collections of expensive items make
    /// each iteration slow enough to hurt the fuzzer's throughput more than the
    /// extra coverage is worth.
    pub fn collection_len(&mut self, cap: usize) -> usize {
        const BOUNDARIES: [usize; 12] = [0, 1, 2, 22, 23, 24, 25, 30, 254, 255, 256, 257];
        let n = match self.choice(4) {
            // Most draws land exactly on a boundary.
            0..=2 => BOUNDARIES[(self.byte() as usize) % BOUNDARIES.len()],
            // The rest spread out, so the generator is not purely boundary-bound.
            _ => self.byte() as usize,
        };
        n.min(cap)
    }

    pub fn nonce(&mut self) -> dugite_primitives::nonce::Nonce {
        use dugite_primitives::nonce::Nonce;
        match self.choice(4) {
            0 => Nonce::Neutral,
            1 => Nonce::Hash(Hash32::ZERO),
            _ => Nonce::Hash(self.hash32()),
        }
    }

    pub fn hash32(&mut self) -> Hash32 {
        let mut bytes = [0u8; 32];
        for b in bytes.iter_mut() {
            *b = self.byte();
        }
        Hash::from_bytes(bytes)
    }

    pub fn hash28(&mut self) -> Hash28 {
        let mut bytes = [0u8; 28];
        for b in bytes.iter_mut() {
            *b = self.byte();
        }
        Hash::from_bytes(bytes)
    }

    /// Exactly `len` bytes. For fixed-width Haskell types: an Ed25519 verification key (32), a
    /// signature (64), and from decoder version 12 (Dijkstra) a bootstrap chain code (32).
    /// [`bytes`](Self::bytes) draws the LENGTH too, which for those types is a value no Haskell
    /// term has. Below version 12 a chain code has no size check (`Keys/Bootstrap.hs` L79-86,
    /// `whenDecoderVersionAtLeast (natVersion @12)`), so earlier eras keep drawing it variable.
    pub fn fixed_bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.byte()).collect()
    }

    /// A bootstrap chain code below decoder version 12, where Haskell checks no size
    /// (`Keys/Bootstrap.hs` L79-86): 0 to 48 bytes, so lengths on both sides of 32 are drawn.
    /// 32, the size every real chain code has, stays the most frequent single length.
    ///
    /// It reads exactly what `bytes(32)` reads, so the rest of an input is drawn as before: the
    /// length draw alone decides the length, at most 32 bytes come from the input, and a longer
    /// chain code repeats them.
    pub fn chain_code_of_any_length(&mut self) -> Vec<u8> {
        const REAL: usize = 32;
        const LONGEST: usize = 48;
        let len = match self.collection_len(usize::MAX) {
            n @ 0..=LONGEST => n,
            256 => REAL + 1,
            257 => LONGEST,
            _ => REAL,
        };
        let drawn: Vec<u8> = (0..len.min(REAL)).map(|_| self.byte()).collect();
        (0..len).map(|i| drawn[i % REAL]).collect()
    }

    pub fn bytes(&mut self, cap: usize) -> Vec<u8> {
        let len = self.collection_len(cap);
        (0..len).map(|_| self.byte()).collect()
    }

    /// A coin amount biased toward the values that break naive width handling:
    /// the CBOR header-width steps and the u64 ceiling.
    pub fn coin(&mut self) -> u64 {
        match self.choice(6) {
            0 => 0,
            1 => 1,
            2 => 23,
            3 => 24,
            4 => u64::MAX,
            _ => self.u64(),
        }
    }

    /// A non-zero amount (`decodePositiveCoin`).
    pub fn positive_lovelace(&mut self) -> Lovelace {
        Lovelace(self.coin().max(1))
    }

    /// The same as [`Gen::coin`], as the `Lovelace` newtype.
    pub fn lovelace(&mut self) -> Lovelace {
        Lovelace(self.coin())
    }

    /// A rational in lowest terms, including the degenerate shapes an encoder
    /// can mishandle.
    ///
    /// Reduced deliberately: `Reader::read_rational` divides by the gcd at
    /// DECODE time, matching Haskell's on-chain `Rational`/`BoundedRatio`,
    /// which is always built through GHC's `%` smart constructor
    /// (`cardano-ledger-binary`'s `decodeIntegralRational`). A generated
    /// `18446744073709551615/18446744073709551615` therefore comes back as
    /// `1/1` — value-preserving normalisation, not an encoder defect. Feeding
    /// the generator non-reduced pairs would manufacture a permanent false
    /// positive instead of a finding.
    pub fn rational(&mut self) -> Rational {
        let (numerator, denominator) = match self.choice(5) {
            0 => (0, 1),
            1 => (1, 1),
            2 => (1, u64::MAX),
            3 => (u64::MAX, 1),
            _ => (self.u64(), self.u64().max(1)),
        };
        let divisor = gcd(numerator, denominator).max(1);
        Rational {
            numerator: numerator / divisor,
            denominator: denominator / divisor,
        }
    }

    /// A `UnitInterval` (`[0, 1]`): the decoder refuses a value above 1, so the plain
    /// [`rational`](Self::rational) (which draws `u64::MAX/1`) builds a value Haskell cannot decode
    /// for rho, tau, `d` and the voting thresholds. Same boundary shapes, folded into `[0, 1]`.
    pub fn unit_interval(&mut self) -> Rational {
        let (numerator, denominator) = match self.choice(5) {
            0 => (0, 1),
            1 => (1, 1),
            2 => (1, u64::MAX),
            3 => (u64::MAX - 1, u64::MAX),
            _ => {
                let (a, b) = (self.u64(), self.u64().max(1));
                (a.min(b), a.max(b).max(1))
            }
        };
        let divisor = gcd(numerator, denominator).max(1);
        Rational {
            numerator: numerator / divisor,
            denominator: denominator / divisor,
        }
    }

    /// A `PositiveInterval` (`BaseTypes.hs` L489-510, rev 95b369053fd3): `minBound =
    /// positiveIntervalEpsilon = 1 % 10^19`, `maxBound = maxBound % 1`. The decoder refuses
    /// anything below `1 % 10^19`, zero included, so a draw below it is a value Haskell cannot
    /// decode (the plain [`rational`](Self::rational) drew `0/1` and `1/u64::MAX` for key 37 and
    /// failed the PPU round trip on the empty input).
    ///
    /// Boundary shapes like `rational`'s, plus both edges of the domain (`1 % 10^19` and
    /// `maxBound % 1`); a random draw below the epsilon is lifted to the smallest numerator that
    /// reaches it, so every other draw is still a free value of the valid domain.
    pub fn positive_interval(&mut self) -> Rational {
        const EPSILON_DEN: u64 = 10_000_000_000_000_000_000; // 10^19, < u64::MAX
        let (numerator, denominator) = match self.choice(6) {
            0 => (1, EPSILON_DEN), // minBound
            1 => (1, 1),
            2 => (u64::MAX, 1), // maxBound
            3 => (3, EPSILON_DEN),
            _ => {
                let (n, d) = (self.u64(), self.u64().max(1));
                // smallest n with n * 10^19 >= d
                (n.max(d.div_ceil(EPSILON_DEN)), d)
            }
        };
        let divisor = gcd(numerator, denominator).max(1);
        Rational {
            numerator: numerator / divisor,
            denominator: denominator / divisor,
        }
    }

    /// An integer straddling the Word64 boundary that #952 turned on.
    ///
    /// `encode_plutus_int` gated the bignum path on `to_i128()` and then called
    /// `encode_int(i128)`, whose `value as u64` SILENTLY TRUNCATES. Haskell's
    /// threshold is Word64: the plain int form covers `[-(2^64) .. 2^64-1]`
    /// only. Integers in `(2^64, i128::MAX]` wrapped mod 2^64, producing a
    /// wrong `script_data_hash` and therefore wrong phase-2.
    pub fn boundary_bigint(&mut self) -> num_bigint::BigInt {
        use num_bigint::BigInt;
        let two_64 = BigInt::from(1u128 << 64);
        match self.choice(10) {
            0 => BigInt::from(0),
            1 => BigInt::from(-1),
            2 => &two_64 - 1, // 2^64 - 1: largest plain uint
            3 => two_64.clone(),
            4 => &two_64 + 1, // first value that must take the bignum path
            5 => BigInt::from(i128::MAX),
            6 => BigInt::from(i128::MIN),
            7 => -(&two_64) - 1,
            8 => -(&two_64),
            _ => BigInt::from(self.u64()),
        }
    }

    pub fn credential(&mut self) -> Credential {
        if self.bool() {
            Credential::VerificationKey(self.hash28())
        } else {
            Credential::Script(self.hash28())
        }
    }

    /// All four `DRep` variants.
    ///
    /// #948 lived here: `encode_drep` emitted a 32-byte DRep KeyHash where CDDL
    /// `drep = [0, addr_keyhash]` wants `bstr(28)`, while `read_drep` rejects
    /// any width but 28 — dugite's own output was self-undecodable. Two
    /// existing tests PINNED the bug by asserting the wrong shape.
    pub fn drep(&mut self) -> DRep {
        match self.choice(4) {
            // CDDL `drep = [0, addr_keyhash]` — bstr(28). `read_drep` builds
            // the value as `read_hash28_cert()?.to_hash32_padded()` and rejects
            // any width but 28, so the in-memory Hash32 is always zero-padded.
            // Generating a full-width hash would come back truncated. #948 was
            // the encoder writing 32 here — self-undecodable output.
            0 => DRep::KeyHash(self.hash28().to_hash32_padded()),
            1 => DRep::ScriptHash(self.hash28()),
            2 => DRep::Abstain,
            _ => DRep::NoConfidence,
        }
    }

    /// All three `Voter` discriminators, over both credential types — five
    /// distinct wire tags. #932's `encode_voter` StakePool arm emitted 32 bytes
    /// where `voter = [4, pool_keyhash]` wants `bstr(28)`.
    pub fn voter(&mut self) -> Voter {
        match self.choice(3) {
            0 => Voter::ConstitutionalCommittee(self.credential()),
            1 => Voter::DRep(self.credential()),
            // `voter = [4, pool_keyhash]` — bstr(28), zero-padded in memory.
            // #932's `encode_voter` StakePool arm emitted 32 here.
            _ => Voter::StakePool(self.hash28().to_hash32_padded()),
        }
    }

    pub fn vote(&mut self) -> Vote {
        match self.choice(3) {
            0 => Vote::No,
            1 => Vote::Yes,
            _ => Vote::Abstain,
        }
    }

    /// Random text of at most `limit` UTF-8 BYTES (`text .size (0 .. limit)`, `textSizeN`):
    /// lossy decoding turns each invalid byte into a 3-byte U+FFFD, so the byte count of the
    /// source is not a bound on the text.
    fn bounded_text(&mut self, limit: usize) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes(64)).into_owned();
        while text.len() > limit {
            text.pop();
        }
        text
    }

    pub fn anchor(&mut self) -> Anchor {
        // `url = text .size (0 .. 128)` (`textSizeN`): lossy UTF-8 turns each invalid byte
        // into a 3-byte U+FFFD, so 64 random bytes can exceed 128 bytes of text.
        let url = self.bounded_text(128);
        Anchor {
            url,
            data_hash: self.hash32(),
        }
    }

    pub fn gov_action_id(&mut self) -> GovActionId {
        GovActionId {
            transaction_id: self.hash32(),
            // `GovActionIx` is a `Word16` (`decodeWord16`).
            action_index: u32::from(self.u32() as u16),
        }
    }

    fn maybe_gov_action_id(&mut self) -> Option<GovActionId> {
        self.chance(180).then(|| self.gov_action_id())
    }

    /// A reward account (`AccountAddress`) — 29 bytes on the wire: one header byte and a 28-byte
    /// credential hash.
    ///
    /// The header is `0b111s_000n` in cardano-ledger `95b369053fd3`,
    /// `Cardano/Ledger/Address.hs` `decodeAccountAddressT` (L938-955): `header .&. 0b11101110 ==
    /// 0b11100000`, so exactly four headers are valid: bit 0 is the network (testnet `0`, mainnet
    /// `1`) and bit 4 the credential kind (key `0`, script `1`), i.e. `0xe0`, `0xe1`, `0xf0`,
    /// `0xf1`. Haskell's `AccountAddress` is a typed network plus credential and cannot hold any
    /// other header, so the generator draws the two bits and builds the header from them, one
    /// entropy byte as before. The earlier `0xe0 | (byte & 0x1f)` produced 32 headers, 28 of which
    /// no `AccountAddress` can have (`0xf9`, the nightly crash).
    pub fn reward_account(&mut self) -> Vec<u8> {
        let b = self.byte();
        let network = b & 1;
        let script_credential = (b >> 1) & 1;
        let mut acct = vec![0xe0 | (script_credential << 4) | network];
        acct.extend(self.hash28().as_bytes());
        acct
    }

    /// Every `ProtocolParamUpdate` key valid under `Era::Conway`.
    ///
    /// This is the shape #951 lived in. The PPU key 26 encoder wrote the ten
    /// `drep_voting_thresholds` elements in the WRONG ORDER — it dropped
    /// `constitution` from index 3, shifted six up, and appended it at index 9
    /// where Haskell puts `treasuryWithdrawal`. The DECODER was always right,
    /// so a dugite-built `ParameterChange` installed the wrong governance
    /// thresholds: the very values that decide whether actions pass.
    ///
    /// Every field is populated with high probability, because the defect is
    /// only observable when the fields around it are populated too — a sparse
    /// map with one threshold set cannot reveal a permutation.
    pub fn ppu(&mut self) -> ProtocolParamUpdate {
        self.ppu_for(PpuShape::Conway)
    }

    /// A `ProtocolParamUpdate` restricted to one era's EXACT key set (issue
    /// #1013 — dugite's decoder became era-gated at a per-key granularity,
    /// not merely "pre-Conway vs Conway+", so a generator that ignores
    /// sub-era gaps produces bytes its own target decoder now legitimately
    /// rejects, a permanent false positive rather than a finding):
    ///
    /// - keys 12/13 (`d`/`extra_entropy`): Shelley/Allegra/Mary/Alonzo only
    ///   (Babbage drops both)
    /// - key 14 (`protocol_version`): every pre-Conway era, dropped in Conway+
    ///   (moved into the HardForkInitiation action)
    /// - key 15 (`min_utxo_value`): Shelley/Allegra/Mary ONLY (Alonzo replaces
    ///   it with `coinsPerUTxOWord` at key 17)
    /// - keys 17-24 (Plutus cost/execution params): Alonzo/Babbage/Conway/
    ///   Dijkstra only — Shelley/Allegra/Mary predate Plutus
    /// - keys 25-33 (voting thresholds, governance params): Conway/Dijkstra
    ///   only
    /// - keys 34-56 (what Dijkstra adds): Dijkstra only
    pub fn ppu_for(&mut self, shape: PpuShape) -> ProtocolParamUpdate {
        use PpuShape::*;

        // Populate nearly always: the point is a dense map, not a realistic one.
        macro_rules! opt {
            ($self:ident, $e:expr) => {
                if $self.chance(230) {
                    Some($e)
                } else {
                    None
                }
            };
        }

        // Keys 12/13 — Shelley/Allegra/Mary/Alonzo; Babbage drops both.
        let has_d_entropy = matches!(shape, ShelleyFamily | Alonzo);
        // Key 14 — every pre-Conway era; Conway/Dijkstra drop it.
        let has_protocol_version = matches!(shape, ShelleyFamily | Alonzo | Babbage);
        // Key 15 — Shelley/Allegra/Mary only.
        let has_min_utxo_value = matches!(shape, ShelleyFamily);
        // Keys 17-24 — Plutus-era cost/execution params.
        let has_plutus_params = matches!(shape, Alonzo | Babbage | Conway | Dijkstra);
        // Keys 25-33 — Conway governance params.
        let has_governance = matches!(shape, Conway | Dijkstra);
        // Keys 34-56 — what Dijkstra adds.
        let has_dijkstra_params = matches!(shape, Dijkstra);

        // Keys 25 and 26 are POSITIONAL ARRAYS — five pool thresholds and ten
        // DRep thresholds — not fifteen independent map keys. A partial group
        // is not representable: the encoder writes the whole array or nothing,
        // so generating three-of-ten would manufacture a false positive rather
        // than a finding.
        //
        // That atomicity is exactly what makes key 26 the #951 shape. All ten
        // values are drawn INDEPENDENTLY so any permutation between encoder
        // and decoder surfaces as two fields swapping values.
        let mut drep_group: [Option<Rational>; 10] = Default::default();
        if has_governance && self.chance(230) {
            for slot in drep_group.iter_mut() {
                *slot = Some(self.unit_interval());
            }
        }
        let mut pool_group: [Option<Rational>; 5] = Default::default();
        if has_governance && self.chance(230) {
            for slot in pool_group.iter_mut() {
                *slot = Some(self.unit_interval());
            }
        }
        // Both halves of key 14 together, or neither.
        // The major version is `decodeVersion` (`mkVersion32`; the ledger decoder expects at most 12).
        let pv = if has_protocol_version && self.chance(230) {
            Some(self.u64() % 13)
        } else {
            None
        };

        ProtocolParamUpdate {
            min_fee_a: opt!(self, self.u64()),
            min_fee_b: opt!(self, self.u64()),
            max_block_body_size: opt!(self, self.word32()),
            max_tx_size: opt!(self, self.word32()),
            max_block_header_size: opt!(self, self.word16()),
            key_deposit: opt!(self, self.lovelace()),
            pool_deposit: opt!(self, self.lovelace()),
            e_max: opt!(self, self.word32()),
            n_opt: opt!(self, self.word16()),
            a0: opt!(self, self.rational()),
            // `UnitInterval` upstream (`ppRho`/`ppTau`): the decoder refuses a value above 1.
            rho: opt!(self, self.unit_interval()),
            tau: opt!(self, self.unit_interval()),
            min_pool_cost: opt!(self, self.lovelace()),
            ada_per_utxo_byte: has_plutus_params
                .then(|| opt!(self, self.lovelace()))
                .flatten(),
            // Key 15 — decoded then DROPPED before #919. Key 17 is
            // coinsPerUTxOWord pre-Babbage and coinsPerUTxOByte after.
            min_utxo_value: has_min_utxo_value
                .then(|| opt!(self, self.lovelace()))
                .flatten(),
            cost_models: has_plutus_params
                .then(|| opt!(self, self.cost_models(matches!(shape, Alonzo | Babbage))))
                .flatten(),
            execution_costs: has_plutus_params
                .then(|| {
                    opt!(
                        self,
                        ExUnitPrices {
                            mem_price: self.rational(),
                            step_price: self.rational(),
                        }
                    )
                })
                .flatten(),
            max_tx_ex_units: has_plutus_params
                .then(|| opt!(self, self.ex_units()))
                .flatten(),
            max_block_ex_units: has_plutus_params
                .then(|| opt!(self, self.ex_units()))
                .flatten(),
            max_val_size: has_plutus_params
                .then(|| opt!(self, self.word32()))
                .flatten(),
            collateral_percentage: has_plutus_params
                .then(|| opt!(self, self.word16()))
                .flatten(),
            max_collateral_inputs: has_plutus_params
                .then(|| opt!(self, self.word16()))
                .flatten(),
            min_fee_ref_script_cost_per_byte: has_governance
                .then(|| opt!(self, self.rational()))
                .flatten(),
            d: has_d_entropy
                .then(|| opt!(self, self.unit_interval()))
                .flatten(),
            extra_entropy: has_d_entropy.then(|| opt!(self, self.nonce())).flatten(),
            // protocol_version is ONE wire key carrying [major, minor], so the
            // two halves must be present or absent together — a lone major
            // cannot be represented and would be a false positive.
            protocol_version_major: pv,
            protocol_version_minor: pv,
            drep_deposit: has_governance
                .then(|| opt!(self, self.lovelace()))
                .flatten(),
            gov_action_deposit: has_governance
                .then(|| opt!(self, self.lovelace()))
                .flatten(),
            gov_action_lifetime: has_governance.then(|| opt!(self, self.word32())).flatten(),
            // Key 26 — the ten DRep voting thresholds, in the order Haskell's
            // `EncCBOR DRepVotingThresholds` writes them. All ten are drawn
            // independently so a permutation is observable.
            dvt_pp_network_group: drep_group[0].clone(),
            dvt_pp_economic_group: drep_group[1].clone(),
            dvt_pp_technical_group: drep_group[2].clone(),
            dvt_pp_gov_group: drep_group[3].clone(),
            dvt_hard_fork: drep_group[4].clone(),
            dvt_no_confidence: drep_group[5].clone(),
            dvt_committee_normal: drep_group[6].clone(),
            dvt_committee_no_confidence: drep_group[7].clone(),
            dvt_constitution: drep_group[8].clone(),
            dvt_treasury_withdrawal: drep_group[9].clone(),
            // Key 25 — the five pool thresholds. Verified CORRECT during the
            // #951 audit; generated anyway so a future regression is caught.
            pvt_motion_no_confidence: pool_group[0].clone(),
            pvt_committee_normal: pool_group[1].clone(),
            pvt_committee_no_confidence: pool_group[2].clone(),
            pvt_hard_fork: pool_group[3].clone(),
            pvt_pp_security_group: pool_group[4].clone(),
            min_committee_size: has_governance.then(|| opt!(self, self.word16())).flatten(),
            committee_term_limit: has_governance.then(|| opt!(self, self.word32())).flatten(),
            drep_activity: has_governance.then(|| opt!(self, self.word32())).flatten(),
            // Dijkstra keys 34-56.
            dijkstra: if has_dijkstra_params {
                self.dijkstra_ppu()
            } else {
                Default::default()
            },
        }
    }

    /// The Dijkstra part of an update: every value drawn over the whole domain of its type
    /// (cardano-ledger 12.0.1 `Dijkstra/PParams.hs`).
    fn dijkstra_ppu(&mut self) -> DijkstraParamUpdate {
        macro_rules! opt {
            ($e:expr) => {
                self.chance(230).then(|| $e)
            };
        }
        DijkstraParamUpdate {
            max_ref_script_size_per_block: opt!(self.u32()),
            max_ref_script_size_per_tx: opt!(self.u32()),
            ref_script_cost_stride: opt!(NonZeroU32::new(self.u32()).unwrap_or(NonZeroU32::MIN)),
            ref_script_cost_multiplier: opt!(self.positive_interval()),
            max_pledge_leverage: opt!(self.chance(170).then(|| self.rational())),
            min_pool_margin: opt!(self.unit_interval()),
            leios_announcement_period_length: opt!(self.u32()),
            leios_vote_period_length: opt!(self.u32()),
            leios_diffusion_period_length: opt!(self.u32()),
            leios_committee_size: opt!(self.u32() as u16),
            leios_quorum_stake_threshold: opt!(self.unit_interval()),
            max_endorser_block_references_size: opt!(self.u32()),
            max_endorser_block_txs_size: opt!(self.u32()),
            max_endorser_block_ex_units: opt!(self.ex_units()),
            max_ref_script_size_per_endorser_block: opt!(self.u32()),
            peras_min_candidate_block_age: opt!(self.u32()),
            peras_healing_factor: opt!(self.positive_interval()),
            peras_cert_boost: opt!(self.u32() as u16),
            peras_target_committee_size: opt!(self.u32() as u16),
            peras_bootstrap_round: opt!(self.chance(170).then(|| self.u32())),
            peras_quorum_threshold_safety_margin: opt!(self.unit_interval()),
            ref_inputs_cost_per_multi_asset_byte: opt!(self.u64()),
            ref_inputs_cost_per_datum_byte: opt!(self.u64()),
        }
    }

    /// A `Word32` protocol-parameter value: the decoder range-checks these keys
    /// (`decodeWord32`), so a wider draw is a value Haskell cannot decode.
    fn word32(&mut self) -> u64 {
        u64::from(self.u32())
    }

    /// A `Word16` protocol-parameter value (`decodeWord16`).
    fn word16(&mut self) -> u64 {
        u64::from(self.u32() as u16)
    }

    pub fn ex_units(&mut self) -> ExUnits {
        ExUnits {
            // `ExUnits` fields are range-checked to `Int64` (`ExUnits` `DecCBOR`): a larger draw
            // is a value cardano-ledger cannot decode.
            mem: self.coin() & (i64::MAX as u64),
            steps: self.coin() & (i64::MAX as u64),
        }
    }

    /// `legacy` is an Alonzo or Babbage update (decoder version < 9): cardano-ledger decodes
    /// its cost models with `decodeCostModelsFailing` / `decodeCostModelLegacy`
    /// (`CostModels.hs` L372-408, rev 95b369053fd3), which accepts only languages 0 and 1 with
    /// EXACTLY 166 (PlutusV1) and 175 (PlutusV2) values. Any other shape is a value Haskell
    /// cannot decode, so generating it made the target's P1 fail on every Alonzo input (#1551).
    /// From Conway on the map is lenient: any length, any language.
    pub fn cost_models(&mut self, legacy: bool) -> CostModels {
        if legacy {
            let exact = |g: &mut Self, n: usize| (0..n).map(|_| g.u64() as i64).collect();
            return CostModels {
                plutus_v1: self.chance(200).then(|| exact(self, 166)),
                plutus_v2: self.chance(200).then(|| exact(self, 175)),
                plutus_v3: None,
                plutus_v4: None,
                unknown_cost_models: BTreeMap::new(),
            };
        }
        let model = |g: &mut Self| {
            let len = g.collection_len(40);
            (0..len).map(|_| g.u64() as i64).collect::<Vec<i64>>()
        };
        let mut unknown_cost_models = BTreeMap::new();
        // Language keys >= 4 only: 0-3 land in the typed fields, and the
        // decoder guarantees that split. Latent on-chain today (#770), carried
        // for byte-exact completeness — so exactly the sort of field a
        // decode-first target can never reach.
        let unknown_len = self.collection_len(6);
        for _ in 0..unknown_len {
            let key = 4u8.saturating_add(self.byte() % 32);
            let costs = model(self);
            unknown_cost_models.insert(key, costs);
        }
        CostModels {
            plutus_v1: self.chance(200).then(|| model(self)),
            plutus_v2: self.chance(200).then(|| model(self)),
            plutus_v3: self.chance(200).then(|| model(self)),
            plutus_v4: self.chance(128).then(|| model(self)),
            unknown_cost_models,
        }
    }

    /// All three `Relay` variants, each with its optional fields exercised.
    pub fn relay(&mut self) -> Relay {
        let port = self.chance(180).then(|| self.u32() as u16);
        match self.choice(3) {
            0 => Relay::SingleHostAddr {
                port,
                ipv4: self.chance(180).then(|| {
                    let mut a = [0u8; 4];
                    for b in a.iter_mut() {
                        *b = self.byte();
                    }
                    a
                }),
                ipv6: self.chance(128).then(|| {
                    let mut a = [0u8; 16];
                    for b in a.iter_mut() {
                        *b = self.byte();
                    }
                    a
                }),
            },
            1 => Relay::SingleHostName {
                port,
                dns_name: self.bounded_text(64),
            },
            _ => Relay::MultiHostName {
                dns_name: self.bounded_text(64),
            },
        }
    }

    /// All seven `GovAction` variants.
    pub fn gov_action(&mut self) -> GovAction {
        match self.choice(7) {
            0 => GovAction::ParameterChange {
                prev_action_id: self.maybe_gov_action_id(),
                protocol_param_update: Box::new(self.ppu()),
                policy_hash: self.chance(128).then(|| self.hash28()),
            },
            1 => GovAction::HardForkInitiation {
                prev_action_id: self.maybe_gov_action_id(),
                protocol_version: (self.u64() % 13, u64::from(self.u32())),
            },
            2 => {
                let len = self.collection_len(30);
                let mut withdrawals = BTreeMap::new();
                for _ in 0..len {
                    let account = self.reward_account();
                    let amount = self.lovelace();
                    withdrawals.insert(account, amount);
                }
                GovAction::TreasuryWithdrawals {
                    withdrawals,
                    policy_hash: self.chance(128).then(|| self.hash28()),
                }
            }
            3 => GovAction::NoConfidence {
                prev_action_id: self.maybe_gov_action_id(),
            },
            4 => {
                let remove_len = self.collection_len(24);
                // `Set (Credential ColdCommitteeRole)`: a set has no order and no duplicates,
                // and the codec writes and returns ledger order (script credentials first).
                let members_to_remove: Vec<Credential> = into_ledger_ordered_map(
                    (0..remove_len)
                        .map(|_| (self.credential(), ()))
                        .collect::<Vec<_>>(),
                )
                .into_iter()
                .map(|(c, ())| c)
                .collect();
                let add_len = self.collection_len(24);
                let mut members_to_add = BTreeMap::new();
                for _ in 0..add_len {
                    let cred = self.credential();
                    let epoch = self.u64();
                    members_to_add.insert(cred, epoch);
                }
                GovAction::UpdateCommittee {
                    prev_action_id: self.maybe_gov_action_id(),
                    members_to_remove,
                    members_to_add,
                    threshold: self.unit_interval(),
                }
            }
            5 => GovAction::NewConstitution {
                prev_action_id: self.maybe_gov_action_id(),
                constitution: Constitution {
                    anchor: self.anchor(),
                    script_hash: self.chance(128).then(|| self.hash28()),
                },
            },
            _ => GovAction::InfoAction,
        }
    }

    pub fn proposal_procedure(&mut self) -> ProposalProcedure {
        ProposalProcedure {
            deposit: self.lovelace(),
            return_addr: self.reward_account(),
            gov_action: self.gov_action(),
            anchor: self.anchor(),
        }
    }

    pub fn voting_procedure(&mut self) -> VotingProcedure {
        VotingProcedure {
            vote: self.vote(),
            anchor: self.chance(160).then(|| self.anchor()),
        }
    }

    pub fn pool_params(&mut self) -> PoolParams {
        let owner_len = self.collection_len(8);
        let relay_len = self.collection_len(4);
        PoolParams {
            operator: self.hash28(),
            vrf_keyhash: self.hash32(),
            pledge: self.lovelace(),
            cost: self.lovelace(),
            margin: self.unit_interval(),
            reward_account: self.reward_account(),
            // `pool_owners` is `Set (KeyHash Staking)` — duplicates are
            // rejected at decode, so dedup keeps a low-entropy input from
            // reading as an encoder defect.
            pool_owners: dedup_preserving_order((0..owner_len).map(|_| self.hash28()).collect()),
            relays: (0..relay_len).map(|_| self.relay()).collect(),
            pool_metadata: self.chance(160).then(|| PoolMetadata {
                url: self.bounded_text(64),
                hash: self.hash32().as_bytes().to_vec(),
            }),
            bls_key: None,
        }
    }
}

impl Gen<'_> {
    /// All 19 `Certificate` variants, round-robin over the discriminant.
    ///
    /// The Conway governance certificates are where #948 lived: `encode_drep`
    /// emitted a 32-byte DRep KeyHash that `read_drep` (which demands 28)
    /// rejects, making dugite's output self-undecodable. It reached every DRep
    /// delegation certificate — `VoteDelegation`, `StakeVoteDelegation`,
    /// `RegStakeVoteDeleg`, `VoteRegDeleg` — and no on-chain corpus in this
    /// repo contains one.
    ///
    /// `choice` covers the full range so no variant is unreachable; a byte
    /// mutator flipping one byte moves between adjacent variants.
    pub fn certificate(&mut self) -> Certificate {
        self.certificate_for(Era::Conway)
    }

    /// A certificate valid for `era`.
    ///
    /// Pre-Conway decoders accept wire tags 0-6 only; Conway adds 7-18 (the
    /// CIP-1694 governance certificates). Generating a Conway certificate in a
    /// Babbage body is rejected at decode — a false positive, not a finding.
    ///
    /// #1023: the reverse direction also has a hole. Wire tags 5
    /// (`GenesisKeyDelegation`, variant index 17) and 6
    /// (`MoveInstantaneousRewards`, variant index 18 — the `_` match arm
    /// below) are hard-rejected by Conway's `ConwayTxCert` decoder
    /// (oracle-verified `IntersectMBO/cardano-ledger` at pinned SHA
    /// `4849c13d6f70e5ab46add9af6e0ec5c537b61f69`,
    /// `eras/conway/impl/.../TxCert.hs:723-724`: explicit `fail` arms, not
    /// merely absent). Generating either for `era >= Era::Conway` is the
    /// same false positive as the pre-Conway case above, just pointed the
    /// other way: `structured_tx_encode`'s self-decodability assertion would
    /// misdiagnose it as a #948-shaped encoder bug.
    ///
    /// The variant indices below are this generator's own; the mapping to wire
    /// tags is in `encode_certificate`. Indices 0-16 are exactly the tags
    /// still valid in Conway (`choice(17)` excludes 17 and 18).
    pub fn certificate_for(&mut self, era: Era) -> Certificate {
        // Indices whose wire tag is <= 6, i.e. representable before Conway.
        const PRE_CONWAY_VARIANTS: [u8; 7] = [0, 1, 4, 5, 6, 17, 18];
        let index = if era >= Era::Dijkstra {
            // Dijkstra has no registration without a deposit (0 and 1).
            2 + self.choice(15)
        } else if era == Era::Conway {
            self.choice(17)
        } else {
            PRE_CONWAY_VARIANTS[(self.byte() as usize) % PRE_CONWAY_VARIANTS.len()]
        };
        match index {
            0 => Certificate::StakeRegistration(self.credential()),
            1 => Certificate::StakeDeregistration(self.credential()),
            2 => Certificate::ConwayStakeRegistration {
                credential: self.credential(),
                deposit: self.lovelace(),
            },
            3 => Certificate::ConwayStakeDeregistration {
                credential: self.credential(),
                refund: self.lovelace(),
            },
            4 => Certificate::StakeDelegation {
                credential: self.credential(),
                pool_hash: self.hash28(),
            },
            5 => Certificate::PoolRegistration(self.pool_params()),
            6 => Certificate::PoolRetirement {
                pool_hash: self.hash28(),
                epoch: self.u64(),
            },
            7 => Certificate::RegDRep {
                credential: self.credential(),
                deposit: self.lovelace(),
                anchor: self.chance(160).then(|| self.anchor()),
            },
            8 => Certificate::UnregDRep {
                credential: self.credential(),
                refund: self.lovelace(),
            },
            9 => Certificate::UpdateDRep {
                credential: self.credential(),
                anchor: self.chance(160).then(|| self.anchor()),
            },
            10 => Certificate::VoteDelegation {
                credential: self.credential(),
                drep: self.drep(),
            },
            11 => Certificate::StakeVoteDelegation {
                credential: self.credential(),
                pool_hash: self.hash28(),
                drep: self.drep(),
            },
            12 => Certificate::RegStakeDeleg {
                credential: self.credential(),
                pool_hash: self.hash28(),
                deposit: self.lovelace(),
            },
            13 => Certificate::CommitteeHotAuth {
                cold_credential: self.credential(),
                hot_credential: self.credential(),
            },
            14 => Certificate::CommitteeColdResign {
                cold_credential: self.credential(),
                anchor: self.chance(160).then(|| self.anchor()),
            },
            15 => Certificate::RegStakeVoteDeleg {
                credential: self.credential(),
                pool_hash: self.hash28(),
                drep: self.drep(),
                deposit: self.lovelace(),
            },
            16 => Certificate::VoteRegDeleg {
                credential: self.credential(),
                drep: self.drep(),
                deposit: self.lovelace(),
            },
            17 => Certificate::GenesisKeyDelegation {
                // `genesis_key_delegation = (5, genesishash, genesis_delegate_hash,
                // vrf_keyhash)`. The first two are blake2b_224 (28 bytes,
                // zero-padded in memory); only vrf_keyhash is a genuine 32.
                genesis_hash: self.hash28().to_hash32_padded(),
                genesis_delegate_hash: self.hash28().to_hash32_padded(),
                vrf_keyhash: self.hash32(),
            },
            _ => {
                let source = if self.bool() {
                    MIRSource::Reserves
                } else {
                    MIRSource::Treasury
                };
                let target = if self.bool() {
                    let len = self.collection_len(24);
                    // `StakeAddressesMIR !(Map (Credential Staking) DeltaCoin)`
                    // (`Shelley/TxCert.hs` L359-361): a map, so no key twice.
                    let pairs: Vec<(Credential, i64)> = (0..len)
                        .map(|_| (self.credential(), self.u64() as i64))
                        .collect();
                    MIRTarget::StakeCredentials(into_ledger_ordered_map(pairs))
                } else {
                    MIRTarget::OtherAccountingPot(self.coin())
                };
                Certificate::MoveInstantaneousRewards { source, target }
            }
        }
    }
}

/// Bootstrap witnesses as the Haskell `Set BootstrapWitness`: `Ord BootstrapWitness = comparing
/// bootstrapWitKeyHash` (`Keys/Bootstrap.hs` L115-116) keys an element by (vkey, chain code,
/// attributes), the signature excluded, so of two witnesses differing only in signature one
/// remains (the first here).
///
/// `bootstrapWitKeyHash` hashes the CONCATENATION `chain code ++ attributes` (L158-190), not the
/// pair. With a 32-byte chain code (decoder version 12) that is the same thing; below it the chain
/// code has any length, so `("ab", "c")` and `("a", "bc")` are the same element.
pub fn unique_bootstrap_witnesses(items: Vec<BootstrapWitness>) -> Vec<BootstrapWitness> {
    dedup_preserving_order_by_key(items, |b| (b.vkey.clone(), bootstrap_key_tail(b)))
}

/// The `chain code ++ attributes` bytes `bootstrapWitKeyHash` hashes after the verification key.
pub fn bootstrap_key_tail(b: &BootstrapWitness) -> Vec<u8> {
    [b.chain_code.as_slice(), b.attributes.as_slice()].concat()
}

/// A list of `(credential, value)` pairs as the Haskell `Map` it models: one entry per key (the
/// first wins here, the decoder keeps the last, so the generator never produces a duplicate for the
/// two to disagree on) in the order the encoder writes and the decoder returns, `Script` before
/// `VerificationKey`, then by hash (`Credential`'s derived `Ord`, `Credential.hs` L98-101 with
/// `ScriptHashObj` declared first).
fn into_ledger_ordered_map<V>(pairs: Vec<(Credential, V)>) -> Vec<(Credential, V)> {
    let rank = |c: &Credential| match c {
        Credential::Script(h) => (0u8, h.as_ref().to_vec()),
        Credential::VerificationKey(h) => (1u8, h.as_ref().to_vec()),
    };
    let mut seen: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut out: Vec<(Credential, V)> = Vec::new();
    for (c, v) in pairs {
        let k = rank(&c);
        if !seen.contains(&k) {
            seen.push(k);
            out.push((c, v));
        }
    }
    out.sort_by_key(|(c, _)| rank(c));
    out
}

/// A Haskell `Map AccountAddress v` as dugite holds it: each key once (the first value wins),
/// in the order the encoder writes and the decoder returns, which is `Ord AccountAddress`
/// (network, then credential with script before key, then hash).
fn into_ledger_ordered_accounts<V>(pairs: Vec<(Vec<u8>, V)>) -> Vec<(Vec<u8>, V)> {
    let mut out: Vec<(Vec<u8>, V)> = Vec::new();
    for (k, v) in pairs {
        if !out.iter().any(|(seen, _)| *seen == k) {
            out.push((k, v));
        }
    }
    out.sort_by(|a, b| dugite_primitives::redeemer_order::cmp_reward_account_ledger(&a.0, &b.0));
    out
}

/// Binary GCD, matching the reduction `Reader::read_rational` applies.
fn gcd(a: u64, b: u64) -> u64 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// Selector bytes from here up make the two output address forms that are rare on chain: a
/// pointer address and a Byron bootstrap address (see [`Gen::address`]).
const RARE_ADDRESS_FORM: u8 = 0xC0;

/// A pointer every Haskell `Ptr` can hold, from 28 bytes already drawn.
///
/// `data Ptr = Ptr SlotNo32 TxIx CertIx` (`Cardano/Ledger/Credential.hs`): a `Word32` and two
/// `Word16`. From decoder version 9 `decodePtr` (`Address.hs` L773-777) refuses anything wider;
/// below it `decodePtrLenient` reads it and `mkPtrNormalized` turns it into `Ptr 0 0 0`, so a
/// wider pointer is no Haskell value in any era and is not generated. The values sit on the
/// steps of the 7-bit variable-length encoding (1, 2, 3 and 5 bytes) and on each type's maximum,
/// the cases `decodeVariableLengthWord32` / `Word16` check for "too many bytes" and "more than
/// 32/16 bits".
fn pointer_from(drawn: &[u8]) -> Pointer {
    let byte = |i: usize| drawn.get(i).copied().unwrap_or(0);
    let slot = match byte(0) % 8 {
        0 => 0,
        1 => 127,
        2 => 128,
        3 => 16_383,
        4 => 16_384,
        5 => 1 << 28,
        6 => u64::from(u32::MAX),
        _ => u64::from(u32::from_be_bytes([byte(1), byte(2), byte(3), byte(4)])),
    };
    let index = |selector: u8, high: u8, low: u8| -> u64 {
        match selector % 8 {
            0 => 0,
            1 => 127,
            2 => 128,
            3 => 16_383,
            4 => 16_384,
            5 => u64::from(u16::MAX),
            _ => u64::from(u16::from_be_bytes([high, low])),
        }
    };
    Pointer {
        slot,
        tx_index: index(byte(5), byte(6), byte(7)),
        cert_index: index(byte(8), byte(9), byte(10)),
    }
}

/// A CBOR head of `major` type with argument `n`, in the shortest form.
fn cbor_head(major: u8, n: u64) -> Vec<u8> {
    let m = major << 5;
    match n {
        0..=23 => vec![m | n as u8],
        24..=0xFF => vec![m | 24, n as u8],
        0x100..=0xFFFF => {
            let mut out = vec![m | 25];
            out.extend((n as u16).to_be_bytes());
            out
        }
        0x1_0000..=0xFFFF_FFFF => {
            let mut out = vec![m | 26];
            out.extend((n as u32).to_be_bytes());
            out
        }
        _ => {
            let mut out = vec![m | 27];
            out.extend(n.to_be_bytes());
            out
        }
    }
}

/// A CBOR byte string holding `content`.
fn cbor_bytes(content: &[u8]) -> Vec<u8> {
    let mut out = cbor_head(2, content.len() as u64);
    out.extend_from_slice(content);
    out
}

/// A Byron bootstrap address, from two credentials already drawn.
///
/// `AddrBootstrap` holds a `Cardano.Chain.Common.Address`: root, attributes and type, written
/// as `[#6.24(bytes .cbor [root, attributes, type]), crc32]`. What the decoder admits
/// (`ByronAddressPayload::from_wire_bytes` has the source lines):
///
/// * the type is `ATVerKey` (0) or `ATRedeem` (2): here the first credential's kind;
/// * the root is 28 bytes: the first credential's hash;
/// * the attributes are a definite map with increasing `Word8` keys and byte-string values.
///   Key 1 is the HD derivation path (a byte string in a byte string), key 2 the network magic
///   (a `Word32` in a byte string), any other key is kept as it is. The second credential's hash
///   picks which of the three are present and gives their content.
fn byron_address(first: &Credential, second: &Credential) -> Address {
    use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};

    let addr_type = match first {
        Credential::VerificationKey(_) => ByronAddrType::PubKey,
        Credential::Script(_) => ByronAddrType::Redeem,
    };
    let mut root = [0u8; 28];
    root.copy_from_slice(first.to_hash().as_bytes());

    let s = second.to_hash();
    let s = s.as_bytes();
    let (with_path, with_magic, with_unknown) = (s[0] & 1 != 0, s[0] & 2 != 0, s[0] & 4 != 0);
    let mut attributes = cbor_head(
        5,
        u64::from(with_path) + u64::from(with_magic) + u64::from(with_unknown),
    );
    if with_path {
        // 0 to 16 bytes of path; on chain it is an encrypted payload of any length.
        let path = &s[2..2 + usize::from(s[1] % 17)];
        attributes.push(0x01);
        attributes.extend(cbor_bytes(&cbor_bytes(path)));
    }
    if with_magic {
        // All four widths of a `Word32`: the top two bits of `s[19]` pick how many bytes count.
        let magic = u32::from_be_bytes([s[20], s[21], s[22], s[23]]) >> (8 * u32::from(s[19] >> 6));
        attributes.push(0x02);
        attributes.extend(cbor_bytes(&cbor_head(0, u64::from(magic))));
    }
    if with_unknown {
        // A key the ledger does not interpret (3 to 23), with a few bytes.
        attributes.push(3 + s[24] % 21);
        attributes.extend(cbor_bytes(&s[25..25 + usize::from(s[24] >> 6)]));
    }

    let payload = ByronAddressPayload {
        addr_type,
        root,
        attributes,
    }
    .to_wire_bytes();
    Address::Byron(ByronAddress { payload })
}

impl Gen<'_> {
    /// An output address: every form Haskell's `Addr` has.
    ///
    /// `data Addr = Addr Network (Credential Payment) StakeReference | AddrBootstrap
    /// BootstrapAddress` (`Cardano/Ledger/Address.hs` L167-169), with `StakeReference =
    /// StakeRefBase | StakeRefPtr | StakeRefNull` (`Credential.hs`): base, pointer, enterprise and
    /// Byron bootstrap, in the outputs of every Shelley-based era.
    ///
    /// A reward (account) address is not one of them: `Addr` has no such constructor, and
    /// `decodeAddrStateLenientT` (L655-663) refuses the reward header bits in every era.
    /// `Address::Reward` exists in dugite for the places an account is carried as an address;
    /// an OUTPUT never holds one.
    ///
    /// ## Entropy layout
    ///
    /// The draws are the ones made when only base and enterprise addresses were generated: one
    /// byte for the network, one selector byte, then two credentials when the selector is even
    /// and one when it is odd. A selector of [`RARE_ADDRESS_FORM`] or above turns the even case
    /// into a Byron address and the odd case into a pointer address, and both are built from the
    /// bytes already drawn. So every input still spends the same bytes on the same fields, and a
    /// stored seed or crash input keeps generating the transaction it did, apart from the form
    /// of a quarter of its output addresses.
    pub fn address(&mut self) -> Address {
        let network = if self.bool() {
            NetworkId::Mainnet
        } else {
            NetworkId::Testnet
        };
        let selector = self.byte();
        let rare = selector >= RARE_ADDRESS_FORM;
        if selector.is_multiple_of(2) {
            let payment = self.credential();
            let stake = self.credential();
            if rare {
                byron_address(&payment, &stake)
            } else {
                Address::Base(BaseAddress {
                    network,
                    payment,
                    stake,
                })
            }
        } else {
            let payment = self.credential();
            if rare {
                let pointer = pointer_from(payment.to_hash().as_bytes());
                Address::Pointer(PointerAddress {
                    network,
                    payment,
                    pointer,
                })
            } else {
                Address::Enterprise(EnterpriseAddress { network, payment })
            }
        }
    }

    /// A `Value`, with the multi-asset map straddling the `encodeMap`
    /// boundaries at BOTH levels.
    ///
    /// #930 lived exactly here: `encode_multi_asset` emitted a definite header
    /// above 23 entries where Haskell's `encodeMap` switches to the indefinite
    /// form, over-counting by one byte at >= 256 entries. On preprod tx
    /// `96ae78f7...` (a 324-entry asset map) that measured 5001 against
    /// `maxValSize=5000` — a false Phase-1 reject.
    pub fn value(&mut self, asset_cap: usize) -> Value {
        let mut multi_asset: MultiAsset = BTreeMap::new();
        let policies = self.collection_len(asset_cap.min(8));
        for _ in 0..policies {
            let policy = self.hash28();
            let assets = self.collection_len(asset_cap);
            let mut inner: BTreeMap<AssetName, u64> = BTreeMap::new();
            for _ in 0..assets {
                // A zero quantity is rejected ("MultiAsset cannot contain
                // zeros") — the ledger's canonical-form rule, not an encoder
                // choice.
                let quantity = self.coin().max(1);
                inner.insert(AssetName(self.bytes(32)), quantity);
            }
            // The decoder rejects an empty asset map under a policy id
            // ("Empty Assets are not allowed"), matching the ledger. Emitting
            // one would be a false positive against the encoder.
            if !inner.is_empty() {
                multi_asset.insert(policy, inner);
            }
        }
        Value {
            coin: self.lovelace(),
            multi_asset,
        }
    }

    pub fn plutus_data(&mut self, depth: u8) -> PlutusData {
        // Bound recursion: the encoder is recursive and a deep tree costs far
        // more per iteration than it buys in coverage.
        if depth == 0 {
            return match self.choice(2) {
                0 => PlutusData::Integer(self.boundary_bigint()),
                _ => PlutusData::Bytes(self.bytes(64)),
            };
        }
        match self.choice(5) {
            0 => {
                let n = self.collection_len(6);
                PlutusData::Constr(
                    self.u64(),
                    (0..n).map(|_| self.plutus_data(depth - 1)).collect(),
                )
            }
            1 => {
                let n = self.collection_len(6);
                PlutusData::Map(
                    (0..n)
                        .map(|_| (self.plutus_data(depth - 1), self.plutus_data(depth - 1)))
                        .collect(),
                )
            }
            2 => {
                let n = self.collection_len(6);
                PlutusData::List((0..n).map(|_| self.plutus_data(depth - 1)).collect())
            }
            3 => PlutusData::Integer(self.boundary_bigint()),
            _ => PlutusData::Bytes(self.bytes(64)),
        }
    }

    pub fn native_script(&mut self, depth: u8) -> NativeScript {
        self.native_script_for(Era::Allegra, depth)
    }

    /// A native script `era` can carry.
    ///
    /// Shelley's `MultiSig` has only constructors 0-3 (signature, all-of,
    /// any-of, m-of-n): cardano-ledger 95b369053fd3
    /// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Scripts.hs` `data
    /// MultiSigRaw`, whose decoder fails on any other key. The timelocks 4
    /// (`InvalidBefore`) and 5 (`InvalidHereafter`) arrive with Allegra's
    /// `Timelock`. A Shelley transaction holding one is not a Shelley
    /// transaction at all, so no encoding of it can be right; generating one
    /// only re-finds that the decoder refuses it.
    pub fn native_script_for(&mut self, era: Era, depth: u8) -> NativeScript {
        if depth == 0 {
            // `script_pubkey = (0, addr_keyhash)` — bstr(28), zero-padded in
            // memory like every other 28-byte hash field.
            return NativeScript::ScriptPubkey(self.hash28().to_hash32_padded());
        }
        let children = |g: &mut Self| {
            let n = g.collection_len(4);
            (0..n)
                .map(|_| g.native_script_for(era, depth - 1))
                .collect::<Vec<_>>()
        };
        let constructors = if era == Era::Shelley { 4 } else { 6 };
        match self.choice(constructors) {
            0 => NativeScript::ScriptPubkey(self.hash28().to_hash32_padded()),
            1 => NativeScript::ScriptAll(children(self)),
            2 => NativeScript::ScriptAny(children(self)),
            3 => NativeScript::ScriptNOfK(self.i64(), children(self)),
            4 => NativeScript::InvalidBefore(SlotNo(self.u64())),
            _ => NativeScript::InvalidHereafter(SlotNo(self.u64())),
        }
    }

    pub fn metadatum(&mut self, depth: u8) -> TransactionMetadatum {
        self.metadatum_bounded(depth, true)
    }

    /// A metadatum. `leaf_bound` is the 64-byte limit on a byte string or text leaf
    /// (`bytes .size (0..64)`, `text .size (0..64)`): Haskell checks it only when the decoder
    /// version is above 2 (`Metadata.hs` L154-185, `dv > natVersion @2`), i.e. from Allegra on,
    /// and Shelley (version 2) accepts leaves of any size.
    pub fn metadatum_bounded(&mut self, depth: u8, leaf_bound: bool) -> TransactionMetadatum {
        // (cap on the byte string, text drawn from that many raw bytes)
        let cap = if leaf_bound { 64 } else { 300 };
        let text = |g: &mut Self| {
            if leaf_bound {
                // `text .size (0..64)` in UTF-8 bytes: lossy decoding turns each invalid byte
                // into a 3-byte U+FFFD, so 64 source bytes can be 192.
                g.bounded_text(64)
            } else {
                String::from_utf8_lossy(&g.bytes(cap)).into_owned()
            }
        };
        if depth == 0 {
            return match self.choice(3) {
                0 => TransactionMetadatum::Int(self.u64() as i128),
                1 => TransactionMetadatum::Bytes(self.bytes(cap)),
                _ => TransactionMetadatum::Text(text(self)),
            };
        }
        match self.choice(5) {
            0 => {
                let n = self.collection_len(6);
                TransactionMetadatum::Map(
                    (0..n)
                        .map(|_| {
                            (
                                self.metadatum_bounded(depth - 1, leaf_bound),
                                self.metadatum_bounded(depth - 1, leaf_bound),
                            )
                        })
                        .collect(),
                )
            }
            1 => {
                let n = self.collection_len(6);
                TransactionMetadatum::List(
                    (0..n)
                        .map(|_| self.metadatum_bounded(depth - 1, leaf_bound))
                        .collect(),
                )
            }
            2 => TransactionMetadatum::Int(self.u64() as i128),
            3 => TransactionMetadatum::Bytes(self.bytes(cap)),
            _ => TransactionMetadatum::Text(text(self)),
        }
    }

    pub fn tx_input(&mut self) -> TransactionInput {
        TransactionInput {
            transaction_id: self.hash32(),
            // `TxIx` is a `Word16` (`BaseTypes.hs` L925-928): a larger index is a value
            // cardano-ledger cannot decode.
            index: u32::from(self.u32() as u16),
        }
    }

    /// A Dijkstra-context transaction output — map form and PlutusV4 script
    /// refs both always valid. Only safe for call sites that know they are
    /// exclusively Dijkstra (e.g. sub-transaction outputs, which have no
    /// meaning in any other era); anything era-parametric must call
    /// `tx_output_for` directly with explicit flags. See that function's
    /// doc comment for why `allow_plutus_v4` cannot default to `true`.
    pub fn tx_output(&mut self) -> TransactionOutput {
        self.tx_output_for(true, 4)
    }

    /// A transaction output. `allow_map_form` is false before Babbage, where
    /// the post-Alonzo map encoding (and therefore inline datums and script
    /// references) does not exist.
    ///
    /// `max_plutus_language` is the highest Plutus language a `script_ref` may carry in the
    /// era the output belongs to (1, 2, 3 or 4), because the era's `mkPlutusScript` refuses the
    /// rest and the decode of the whole output fails: Babbage `eraMaxLanguage = PlutusV2`
    /// (`Babbage/Scripts.hs` L58-68), Conway `PlutusV3` (`Conway/Scripts.hs` L91-104), Dijkstra
    /// `PlutusV4`. Native scripts and every language up to the maximum are generated.
    pub fn tx_output_for(
        &mut self,
        allow_map_form: bool,
        max_plutus_language: u8,
    ) -> TransactionOutput {
        // The two output encodings are not interchangeable, and `is_legacy`
        // selects between them:
        //
        //   legacy (Shelley array): [address, value] or [address, value, datum_hash]
        //   post-Alonzo (map):      {0: address, 1: value, 2: datum, 3: script_ref}
        //
        // The legacy form has no slot for a script_ref or an inline datum, so a
        // legacy output carrying either is not representable — the encoder
        // drops it and the round-trip reports a difference the encoder did not
        // cause. Conway bodies do still contain legacy outputs (simple change
        // outputs), so both shapes are generated; they are just kept coherent.
        let is_legacy = !allow_map_form || self.bool();

        let datum = if is_legacy {
            match self.choice(2) {
                0 => OutputDatum::None,
                _ => OutputDatum::DatumHash(self.hash32()),
            }
        } else {
            match self.choice(3) {
                0 => OutputDatum::None,
                1 => OutputDatum::DatumHash(self.hash32()),
                _ => OutputDatum::InlineDatum {
                    data: self.plutus_data(2),
                    raw_cbor: None,
                },
            }
        };

        let script_ref = (!is_legacy && self.chance(100)).then(|| {
            // choice 0 is the native script, choice n is `PlutusV<n>`.
            match self.choice(max_plutus_language.clamp(1, 4) + 1) {
                0 => ScriptRef::native(self.native_script(2)),
                1 => ScriptRef::PlutusV1(self.bytes(64)),
                2 => ScriptRef::PlutusV2(self.bytes(64)),
                3 => ScriptRef::PlutusV3(self.bytes(64)),
                _ => ScriptRef::PlutusV4(self.bytes(64)),
            }
        });

        TransactionOutput {
            address: self.address(),
            value: self.value(24),
            datum,
            script_ref,
            is_legacy,
            raw_cbor: None,
        }
    }

    /// A witness set, including the bootstrap witnesses that #939 turned on.
    ///
    /// Conway witness keys 0/1/2/3/6/7 need CBOR tag 258 from PV9
    /// (`encodeWithSetTag`) — omitted entirely before #939. Bootstrap
    /// witnesses (key 2) sort by the Byron address-root hash, NOT `WitVKey`'s
    /// blake2b224(vkey), and appear in no fixture in this repo.
    pub fn witness_set(&mut self) -> TransactionWitnessSet {
        self.witness_set_for(Era::Conway)
    }

    /// A witness set valid for `era`.
    ///
    /// The witness-set key space grew with the eras and the decoders hard-reject
    /// an out-of-era key:
    ///
    ///   Shelley   keys 0-2   (vkey, native scripts, bootstrap)
    ///   Alonzo    + 3 (plutus_v1), 4 (plutus_data), 5 (redeemers)
    ///   Babbage   + 6 (plutus_v2)
    ///   Conway    + 7 (plutus_v3)
    ///   Dijkstra  + 8 (plutus_v4)
    pub fn witness_set_for(&mut self, era: Era) -> TransactionWitnessSet {
        let has_plutus_v1 = era >= Era::Alonzo;
        let has_plutus_v2 = era >= Era::Babbage;
        let has_plutus_v3 = era >= Era::Conway;
        let vkeys = self.collection_len(24);
        let boots = self.collection_len(8);
        let natives = self.collection_len(8);
        let datums = self.collection_len(8);
        let redeemers = self.collection_len(8);
        // From Conway on, redeemers are a MAP keyed by `[tag, index]`, so two
        // redeemers sharing a key are not representable — the second silently
        // replaces the first. (The pre-Conway list form does allow duplicates;
        // that is what the `babbage_dup_redeemer_tx_572a9da4` fixture pins.)
        // Generating a collision would look like an encoder dropping data.
        let mut redeemer_set: Vec<Redeemer> = Vec::new();
        for _ in 0..redeemers {
            let redeemer = Redeemer {
                tag: match self.choice(if era >= Era::Conway { 6 } else { 4 }) {
                    0 => RedeemerTag::Spend,
                    1 => RedeemerTag::Mint,
                    2 => RedeemerTag::Cert,
                    3 => RedeemerTag::Reward,
                    4 => RedeemerTag::Vote,
                    _ => RedeemerTag::Propose,
                },
                index: self.u32(),
                data: self.plutus_data(2),
                ex_units: self.ex_units(),
            };
            if !redeemer_set
                .iter()
                .any(|r| r.tag == redeemer.tag && r.index == redeemer.index)
            {
                redeemer_set.push(redeemer);
            }
        }

        let script_list = |g: &mut Self, cap: usize| {
            let n = g.collection_len(cap);
            dedup_preserving_order((0..n).map(|_| g.bytes(64)).collect::<Vec<_>>())
        };
        TransactionWitnessSet {
            // Every witness-set collection is a CBOR `Set` from Conway on
            // (keys 0/1/2/3/4/6/7 carry tag 258 — #939), and the decoder
            // enforces uniqueness. A low-entropy input makes every generated
            // item identical, so dedup is what keeps that from reading as an
            // encoder defect.
            vkey_witnesses: dedup_preserving_order(
                (0..vkeys)
                    .map(|_| VKeyWitness {
                        vkey: self.fixed_bytes(32),
                        signature: self.fixed_bytes(64),
                    })
                    .collect(),
            ),
            native_scripts: dedup_preserving_order(
                (0..natives)
                    .map(|_| self.native_script_for(era, 2))
                    .collect(),
            ),
            // `instance Ord BootstrapWitness where compare = comparing bootstrapWitKeyHash`
            // (`Keys/Bootstrap.hs` L115-116): the set is keyed by the hash of (vkey, chain code,
            // attributes), the signature excluded, so two witnesses differing only in signature
            // are one element and the decoder keeps one of them.
            bootstrap_witnesses: unique_bootstrap_witnesses(
                (0..boots)
                    .map(|_| BootstrapWitness {
                        vkey: self.fixed_bytes(32),
                        signature: self.fixed_bytes(64),
                        chain_code: if era >= Era::Dijkstra {
                            self.fixed_bytes(32)
                        } else {
                            self.chain_code_of_any_length()
                        },
                        attributes: self.bytes(32),
                    })
                    .collect(),
            ),
            plutus_v1_scripts: if has_plutus_v1 {
                script_list(self, 4)
            } else {
                Vec::new()
            },
            plutus_v2_scripts: if has_plutus_v2 {
                script_list(self, 4)
            } else {
                Vec::new()
            },
            plutus_v3_scripts: if has_plutus_v3 {
                script_list(self, 4)
            } else {
                Vec::new()
            },
            plutus_v4_scripts: if era >= Era::Dijkstra {
                script_list(self, 4)
            } else {
                Vec::new()
            },
            plutus_data: if has_plutus_v1 {
                dedup_preserving_order((0..datums).map(|_| self.plutus_data(2)).collect())
            } else {
                Vec::new()
            },
            redeemers: if has_plutus_v1 {
                redeemer_set
            } else {
                Vec::new()
            },
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        }
    }

    /// Body key 24: a credential to its data or null, each credential once.
    fn required_top_level_guards(&mut self) -> Vec<(Credential, Option<PlutusData>)> {
        let n = self.collection_len(4);
        let guards = (0..n)
            .map(|_| {
                let credential = self.credential();
                (credential, self.chance(128).then(|| self.plutus_data(2)))
            })
            .collect();
        dedup_preserving_order_by_key(guards, |(credential, _)| credential.clone())
    }

    pub fn auxiliary_data(&mut self) -> AuxiliaryData {
        self.auxiliary_data_for(Era::Conway)
    }

    /// Auxiliary data for `era`.
    ///
    /// Native scripts are generated for every era that can carry them in
    /// auxiliary data: Allegra and Mary as `[metadata, [* native_script]]`,
    /// Alonzo onward under `tag(259)`. Shelley auxiliary data is a metadata map
    /// and nothing else (`ShelleyTxAuxDataRaw` has one field, cardano-ledger
    /// 95b369053fd3 `eras/shelley/impl/src/Cardano/Ledger/Shelley/TxAuxData.hs`),
    /// so a Shelley aux carrying a script has no encoding to test.
    pub fn auxiliary_data_for(&mut self, era: Era) -> AuxiliaryData {
        let labels = self.collection_len(8);
        let natives = self.collection_len(4);
        let natives = if era == Era::Shelley { 0 } else { natives };
        let mut metadata = BTreeMap::new();
        for _ in 0..labels {
            metadata.insert(self.u64(), self.metadatum_bounded(2, era != Era::Shelley));
        }
        AuxiliaryData {
            metadata,
            native_scripts: (0..natives)
                .map(|_| self.native_script_for(era, 2))
                .collect(),
            plutus_v1_scripts: Vec::new(),
            plutus_v2_scripts: Vec::new(),
            plutus_v3_scripts: Vec::new(),
            plutus_v4_scripts: if era >= Era::Dijkstra {
                let n = self.collection_len(4);
                (0..n).map(|_| self.bytes(64)).collect()
            } else {
                Vec::new()
            },
            raw_cbor: None,
        }
    }

    /// A whole transaction for `era`, populating every body field the era's
    /// wire type actually carries.
    ///
    /// Era-awareness is the point, not a nicety. Leaving the era-specific
    /// fields empty is what let tx-body key 6 (`update`) sit with NO encoder
    /// arm at all while three decoders populated it — a pre-Conway transaction
    /// carrying a param update re-encoded into a body missing key 6, changing
    /// the transaction id. The Dijkstra-only fields (`sub_transactions`,
    /// `account_balance_intervals`, `direct_deposits`, `guards`) were in the
    /// same position: decoded, never generated, never checked.
    pub fn transaction(&mut self, era: Era) -> Transaction {
        let pre_conway = era < Era::Conway;
        let dijkstra = era >= Era::Dijkstra;

        // The per-era tx-body key matrix, taken from what the decoders actually
        // ACCEPT (they hard-reject an out-of-era key, per upstream's per-era
        // `SparseKeyed` `bodyFields` catch-all). Generating a field the target
        // era cannot carry is a false positive, not a finding — a Shelley body
        // with key 8 is rejected by the Shelley decoder, and correctly so.
        //
        //   Shelley                  keys 0-7
        //   Allegra / Mary / Alonzo  + 8 (validity_interval_start), 9 (mint)
        //   Alonzo only              + 11, 13, 14, 15
        //   Babbage                  + 11, 13-18
        //   Conway+                  + 19-22; key 6 (update) is GONE
        //   Dijkstra                 + 23, 25, 26 and key-14 guards
        let has_validity_start = era >= Era::Allegra;
        let has_mint = era >= Era::Allegra;
        let has_alonzo_keys = era >= Era::Alonzo; // 11, 13, 14, 15
        let has_babbage_keys = era >= Era::Babbage; // 16, 17, 18
        let has_conway_gov = era >= Era::Conway; // 19-22

        // The highest Plutus language a reference script may carry in this era's outputs.
        let max_plutus_language: u8 = match era {
            Era::Dijkstra => 4,
            Era::Conway => 3,
            _ => 2,
        };
        let inputs = self.collection_len(30);
        let outputs = self.collection_len(24);
        let certs = self.collection_len(19);
        let collateral = self.collection_len(8);
        let ref_inputs = self.collection_len(8);
        let signers = self.collection_len(24);
        let withdrawal_count = self.collection_len(24);
        let proposals = self.collection_len(6);
        let voters = self.collection_len(6);
        let mint_policies = self.collection_len(6);

        let mut withdrawals = BTreeMap::new();
        for _ in 0..withdrawal_count {
            withdrawals.insert(self.reward_account(), self.lovelace());
        }

        let mut mint: BTreeMap<PolicyId, BTreeMap<AssetName, i64>> = BTreeMap::new();
        for _ in 0..mint_policies {
            let policy = self.hash28();
            let assets = self.collection_len(24);
            let mut inner: BTreeMap<AssetName, i64> = BTreeMap::new();
            for _ in 0..assets {
                // Mint quantities are signed: a burn is negative. Both signs
                // matter to the encoder's integer path. Zero is not
                // representable ("MultiAsset cannot contain zeros").
                let quantity = match self.u64() as i64 {
                    0 => 1,
                    other => other,
                };
                inner.insert(AssetName(self.bytes(32)), quantity);
            }
            // Empty asset maps are rejected by the decoder, as in the ledger.
            if !inner.is_empty() {
                mint.insert(policy, inner);
            }
        }

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        for _ in 0..voters {
            let voter = self.voter();
            // `VotingProcedures` requires every voter to carry at least one vote
            // ("VotingProcedures require votes, but Voter: ... didn't have any").
            let n = self.collection_len(4).max(1);
            let mut inner = BTreeMap::new();
            for _ in 0..n {
                inner.insert(self.gov_action_id(), self.voting_procedure());
            }
            voting_procedures.insert(voter, inner);
        }

        // Conway `Set`-typed body fields are decoded with EnforceNoDuplicates,
        // so a duplicate is rejected at the strict-set layer before Phase-1
        // ever runs (#925). Generating one would be a permanent false positive:
        // the encoder is not what rejects it.
        let mut input_set: Vec<TransactionInput> = (0..inputs).map(|_| self.tx_input()).collect();
        input_set.sort();
        input_set.dedup();
        let mut collateral_set: Vec<TransactionInput> =
            (0..collateral).map(|_| self.tx_input()).collect();
        collateral_set.sort();
        collateral_set.dedup();
        let mut ref_input_set: Vec<TransactionInput> =
            (0..ref_inputs).map(|_| self.tx_input()).collect();
        ref_input_set.sort();
        ref_input_set.dedup();
        // Only the low 28 bytes of a `required_signers` entry reach the wire
        // (`addr_keyhash` is bstr(28)); the decoder pads back to Hash32. A
        // generated hash with non-zero high bytes would come back truncated —
        // the fixture's fault, not the encoder's.
        let mut signer_set: Vec<Hash32> = (0..signers)
            .map(|_| self.hash28().to_hash32_padded())
            .collect();
        signer_set.sort();
        signer_set.dedup();

        // `certificates` and `proposal_procedures` are OSet: still sets (tag 258
        // is UNCONDITIONAL upstream, no PV gate), so duplicates are rejected —
        // but ORDER IS LOAD-BEARING, since a registration must precede the
        // delegation that uses it. Running them through a sorting dedup was
        // #940. Dedup here keeps first occurrence and preserves order.
        let mut cert_set: Vec<Certificate> = Vec::new();
        for _ in 0..certs {
            let cert = self.certificate_for(era);
            if !cert_set.contains(&cert) {
                cert_set.push(cert);
            }
        }
        let mut proposal_set: Vec<ProposalProcedure> = Vec::new();
        for _ in 0..proposals {
            let proposal = self.proposal_procedure();
            if !proposal_set.contains(&proposal) {
                proposal_set.push(proposal);
            }
        }

        // ── Dijkstra-only body fields (keys 23, 25, 26 and the key-14 guards)
        let mut sub_txs: Vec<SubTransaction> = Vec::new();
        let mut balance_intervals: Vec<(Vec<u8>, AccountBalanceInterval)> = Vec::new();
        let mut direct_deposits: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        let mut guard_set: Vec<Credential> = Vec::new();
        if dijkstra {
            let n = self.collection_len(4);
            for _ in 0..n {
                sub_txs.push(self.sub_transaction());
            }
            // `sub_transactions` is an OMap keyed by TxId; duplicates are
            // rejected (`EnforceNoDuplicates`) and the decoder derives each key
            // from the sub-body's OWN bytes — which excludes `witness_set` and
            // `auxiliary_data` (those are separate elements of the
            // `[body, wits, auxData]` record, #1010). A plain
            // `dedup_preserving_order` (full-struct equality) therefore
            // UNDER-dedups: two generated sub-txs with identical body fields
            // but different witness sets are NOT equal as Rust values, so
            // nothing removes them, yet they encode to the same body bytes —
            // hence the same TxId — and the real OMap-key-derivation the
            // decoder performs correctly rejects the result as a duplicate.
            // Dedup on the body-only projection instead, matching what
            // actually determines the wire key.
            sub_txs = dedup_preserving_order_by_key(sub_txs, |sub| {
                let mut body_only = sub.clone();
                body_only.tx_id = Default::default();
                body_only.witness_set = TransactionWitnessSet::default();
                body_only.auxiliary_data = None;
                body_only.raw_body_cbor = None;
                body_only.raw_witness_cbor = None;
                body_only
            });

            let n = self.collection_len(8);
            for _ in 0..n {
                // At least one bound MUST be Some — the decoder rejects
                // `[null, null]`, so generating it would be a false positive.
                let (lower, upper) = match self.choice(3) {
                    0 => (Some(self.lovelace()), None),
                    1 => (None, Some(self.lovelace())),
                    _ => (Some(self.lovelace()), Some(self.lovelace())),
                };
                balance_intervals.push((
                    self.reward_account(),
                    AccountBalanceInterval {
                        lower,
                        upper,
                        exact: None,
                    },
                ));
            }
            // A Haskell `Map AccountAddress _`: unique keys, ledger order.
            balance_intervals = into_ledger_ordered_accounts(balance_intervals);

            let n = self.collection_len(8);
            for _ in 0..n {
                direct_deposits.insert(self.reward_account(), self.lovelace());
            }

            let n = self.collection_len(16);
            // An `OSet`: unique, in the order drawn. The encoder must keep that order.
            guard_set = dedup_preserving_order((0..n).map(|_| self.credential()).collect());
        }

        let body = TransactionBody {
            inputs: input_set,
            outputs: (0..outputs)
                .map(|_| self.tx_output_for(has_babbage_keys, max_plutus_language))
                .collect(),
            fee: self.lovelace(),
            // `stbrTtl :: !SlotNo` is mandatory in Shelley (`Shelley/TxBody.hs` L212-217); from
            // Allegra the upper bound of the validity interval is optional.
            ttl: {
                let present = self.chance(180);
                let slot = SlotNo(self.u64());
                (present || era == Era::Shelley).then_some(slot)
            },
            certificates: cert_set,
            withdrawals,
            auxiliary_data_hash: self.chance(180).then(|| self.hash32()),
            validity_interval_start: (has_validity_start && self.chance(180))
                .then(|| SlotNo(self.u64())),
            mint: if has_mint { mint } else { BTreeMap::new() },
            script_data_hash: (has_alonzo_keys && self.chance(180)).then(|| self.hash32()),
            collateral: if has_alonzo_keys {
                collateral_set
            } else {
                Vec::new()
            },
            // Key 14 has one wire slot. On Dijkstra the encoder composes it
            // from `guards`; generating both would make the projection
            // ambiguous, so only one is populated per era.
            required_signers: if dijkstra || !has_alonzo_keys {
                Vec::new()
            } else {
                signer_set
            },
            network_id: (has_alonzo_keys && self.chance(128)).then(|| self.byte() & 1),
            collateral_return: (has_babbage_keys && self.chance(128))
                .then(|| self.tx_output_for(true, max_plutus_language)),
            total_collateral: (has_babbage_keys && self.chance(128)).then(|| self.lovelace()),
            reference_inputs: if has_babbage_keys {
                ref_input_set
            } else {
                Vec::new()
            },
            // Body key 6 — pre-Conway only. Conway replaces the
            // genesis-delegate update mechanism with governance
            // proposal_procedures (key 20), so a Conway body must not carry it.
            update: (pre_conway && self.chance(180)).then(|| self.update_proposal(era)),
            voting_procedures: if has_conway_gov {
                voting_procedures
            } else {
                BTreeMap::new()
            },
            proposal_procedures: if has_conway_gov {
                proposal_set
            } else {
                Vec::new()
            },
            treasury_value: (has_conway_gov && self.chance(128)).then(|| self.lovelace()),
            // `decodePositiveCoin`: a zero donation is a decode failure.
            donation: (has_conway_gov && self.chance(128)).then(|| self.positive_lovelace()),
            sub_transactions: if dijkstra { sub_txs } else { Vec::new() },
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: if dijkstra {
                self.required_top_level_guards()
            } else {
                Vec::new()
            },
            account_balance_intervals: if dijkstra {
                balance_intervals
            } else {
                Vec::new()
            },
            direct_deposits: if dijkstra {
                direct_deposits
            } else {
                BTreeMap::new()
            },
            // Body key 14 is `guards` from Dijkstra on and `required_signers`
            // before it. The decoder populates BOTH from the same wire set, so
            // only one of them is generated per era.
            guards: if dijkstra { guard_set } else { Vec::new() },
        };

        Transaction {
            hash: Default::default(),
            era,
            body,
            witness_set: self.witness_set_for(era),
            // `is_valid` is only on the wire for Alonzo..Conway.
            //
            // Before Alonzo the phase-2 validity flag does not exist — dugite's
            // standalone format keeps a byte for it, and the Shelley/Allegra/
            // Mary decoders read it and force `true`. From Dijkstra it is
            // removed again (CIP-0167: the standalone shape is array(3), and
            // validity is determined by phase-2 evaluation rather than
            // signalled by the author), so the encoder omits it and the decoder
            // defaults to `true`.
            //
            // Generating `false` outside that window fails the round-trip on a
            // field the era does not carry.
            is_valid: !(Era::Alonzo..=Era::Conway).contains(&era) || self.bool(),
            auxiliary_data: self.chance(180).then(|| self.auxiliary_data_for(era)),
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }
}

/// Every era `encode_transaction` can emit, with its HFC id from `decode_transaction`'s dispatch
/// table. Byron is excluded: its standalone form is `tag(30, bstr(...))` and there is no Byron
/// encoder, so P1-P3 do not apply.
pub const ENCODABLE_ERAS: [(Era, u16); 7] = [
    (Era::Shelley, 1),
    (Era::Allegra, 2),
    (Era::Mary, 3),
    (Era::Alonzo, 4),
    (Era::Babbage, 5),
    (Era::Conway, 6),
    (Era::Dijkstra, 7),
];

/// The whole body of `fuzz_structured_tx_encode`, as a function the target and the regression
/// tests both call, so a test drives exactly the prologue the target runs: the first entropy byte
/// selects the era (`byte % 7`), the rest builds the transaction, and P1 (self-decodability), P3
/// (idempotence) and P2 (structural fixpoint) are checked in that order. `Err` carries the message
/// the target panics with.
pub fn check_structured_tx(data: &[u8]) -> Result<Era, String> {
    use dugite_serialization::{decode_transaction, encode_transaction};
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut gen = Gen::new(data);
    let (era, era_id) = ENCODABLE_ERAS[(gen.byte() as usize) % ENCODABLE_ERAS.len()];
    let tx = gen.transaction(era);

    let encoded = encode_transaction(&tx);
    let decoded = decode_transaction(era_id, &encoded).map_err(|e| {
        format!(
            "era {era:?}: encode_transaction emitted bytes its OWN decoder rejects: {e}\n\
             This is the #948 shape (encoder and decoder disagreeing on a \
             field's wire width or framing) and is always a bug.\n\
             tx      = {tx:#?}\n\
             encoded = {}",
            hex(&encoded),
        )
    })?;

    let re_encoded = encode_transaction(&decoded);
    if encoded != re_encoded {
        return Err(format!(
            "era {era:?}: encoder is not idempotent \u{2014} E(D(E(tx))) != E(tx)\n\
             first  = {}\n\
             second = {}",
            hex(&encoded),
            hex(&re_encoded),
        ));
    }

    let mut original = tx.clone();
    let mut round_tripped = decoded;
    normalise_for_comparison(&mut original);
    normalise_for_comparison(&mut round_tripped);
    if original != round_tripped {
        return Err(format!(
            "era {era:?}: generated transaction did not survive encode -> decode intact\n\
             before = {original:#?}\n\
             after  = {round_tripped:#?}",
        ));
    }
    Ok(era)
}

/// Clear the "as received on the wire" caches, so P2 compares SEMANTICS
/// rather than bytes.
///
/// These are the only fields that may legitimately differ between a
/// wire-decoded transaction and one decoded from our own re-encoding, and they
/// are identifiable by a rule rather than by taste: every one caches the
/// ORIGINAL encoding so that a hash taken over the received bytes stays valid.
/// Canonicalising an indefinite-length array to a definite one on re-encode
/// changes them all, correctly.
///
/// Most are `#[serde(skip)]`, which is a good first filter but NOT the
/// definition — `OutputDatum::InlineDatum::raw_cbor` and
/// `ScriptRef::NativeScript::raw_cbor` are deliberately kept in bincode so LSM
/// round-trips preserve them, and are still wire-bytes caches.
/// The test is what the field holds, not how it is serialised.
///
/// `hash` belongs to the same family — blake2b-256 over the body bytes AS
/// RECEIVED. Byte-level agreement is covered by P3, and the canonical-input
/// case by P4.
///
/// Everything else is compared: all 24 body fields, the full witness set,
/// auxiliary data, sub-transactions, era and `is_valid`, via the `PartialEq`
/// the types already derive.
///
/// Getting this list WRONG in the safe direction (nulling something that is
/// not a cache) would silently weaken the target, which is the defect this
/// rewrite exists to remove. The rule above is what keeps it honest: if a new
/// field appears here, it must be `#[serde(skip)]` and documented as
/// preserving the wire encoding.
pub fn normalise_for_comparison(tx: &mut Transaction) {
    tx.hash = Default::default();
    tx.raw_cbor = None;
    tx.raw_body_cbor = None;
    tx.raw_witness_cbor = None;

    for output in &mut tx.body.outputs {
        clear_output_caches(output);
    }
    if let Some(output) = tx.body.collateral_return.as_mut() {
        clear_output_caches(output);
    }
    for sub in &mut tx.body.sub_transactions {
        sub.raw_body_cbor = None;
        sub.raw_witness_cbor = None;
        // `tx_id` is `blake2b_256(raw_sub_body_cbor)`, recomputed by the
        // decoder from the sub-body's own bytes — the same derived-from-wire
        // family as `Transaction.hash`, and equally not something the encoder
        // round-trips.
        sub.tx_id = Default::default();
        for output in &mut sub.outputs {
            clear_output_caches(output);
        }
        // #1010: a sub-tx has its OWN witness set / auxiliary data, subject
        // to the exact same wire-bytes-cache rule as the top-level tx's.
        sub.witness_set.raw_redeemers_cbor = None;
        sub.witness_set.raw_plutus_data_cbor = None;
        sub.witness_set.original_script_data_hash = None;
        if let Some(aux) = sub.auxiliary_data.as_mut() {
            aux.raw_cbor = None;
        }
    }

    tx.witness_set.raw_redeemers_cbor = None;
    tx.witness_set.raw_plutus_data_cbor = None;
    tx.witness_set.original_script_data_hash = None;

    if let Some(aux) = tx.auxiliary_data.as_mut() {
        aux.raw_cbor = None;
    }

    canonicalise_set_order(tx);
}

/// Sort the CBOR `Set`-typed fields, and only those.
///
/// From Conway on, `encode_set_for_era` emits `#6.258([* a])` with items sorted
/// lexicographically by their CBOR encoding. A transaction whose inputs arrived
/// in some other order therefore comes back reordered — correctly. Comparing
/// order here would report that canonicalisation as a defect.
///
/// The distinction is the ledger's own and is load-bearing in BOTH directions:
///
/// - `Set` fields (inputs, collateral, required_signers, reference_inputs)
///   decode into a Haskell `Set`, so their order is unobservable and sorting
///   both sides discards nothing real.
/// - `OSet` fields (`certificates`, `proposal_procedures`) are NOT sorted here,
///   because they are not sorted by the encoder either — order is semantically
///   load-bearing (a registration must precede the delegation that uses it).
///   Running them through the sorting encoder was #940. Sorting them here would
///   re-hide it.
///
/// Witness-set collections are likewise left alone: the encoder emits them in
/// the order given (#939 established that sorting them would BE the
/// divergence, since Haskell replays original bytes via `encodePreEncoded`).
///
/// Pre-Conway eras use a plain array and preserve order, so no sorting is
/// applied there — a reordering in those eras would be a real defect and stays
/// visible.
fn canonicalise_set_order(tx: &mut Transaction) {
    // Redeemers and datums are canonicalised in EVERY era — only their
    // container shape is era-gated (Conway map vs pre-Conway list), not the
    // ordering. `encode_redeemers` sorts by ascending `(tag, index)` — which
    // is literally the Conway map key — and `encode_datums` by ascending datum
    // hash. Both are pinned by unit tests in dugite-serialization
    // (`encode_redeemers_sorts_by_tag_then_index`,
    // `encode_datums_sorts_by_hash_and_tags_conway`).
    //
    // Any deterministic total order works here; these two only have to make
    // the comparison order-insensitive, not reproduce the encoder's exact
    // permutation. Sorting is stable, so duplicate keys (the
    // `babbage_dup_redeemer_tx_572a9da4` fixture has two) keep their relative
    // order on both sides.
    tx.witness_set
        .redeemers
        .sort_by_key(|r| (redeemer_tag_ord(&r.tag), r.index));
    tx.witness_set
        .plutus_data
        .sort_by_cached_key(dugite_serialization::encode_plutus_data);

    if !matches!(tx.era, Era::Conway | Era::Dijkstra) {
        return;
    }

    tx.body.inputs.sort();
    tx.body.collateral.sort();
    tx.body.reference_inputs.sort();
    tx.body.required_signers.sort_by_key(|h| h.0);

    // Body key 14 is ONE wire field with TWO in-memory views: the Conway
    // decoder fills `guards` with the full credential list AND
    // `required_signers` with the key-hash subset, from the same set. So a
    // transaction built with only `required_signers` populated comes back with
    // `guards` derived from it — correct, and not a difference the encoder
    // introduced. Pre-Dijkstra, `guards` is not independently representable,
    // so it is replaced by that projection on both sides.
    if tx.era < Era::Dijkstra {
        // Pre-Dijkstra, key 14 IS `required_signers`; `guards` is only the
        // decoder's derived view, so it is replaced by that projection.
        tx.body.guards = tx
            .body
            .required_signers
            .iter()
            .map(|h32| {
                let mut bytes = [0u8; 28];
                bytes.copy_from_slice(&h32.as_bytes()[..28]);
                Credential::VerificationKey(Hash::from_bytes(bytes))
            })
            .collect();
    } else {
        // From Dijkstra, key 14 IS `guards`; `required_signers` is the derived
        // view (the key-hash subset, padded to Hash32), so it is replaced by
        // that projection instead. Same field, opposite direction.
        tx.body.required_signers = tx
            .body
            .guards
            .iter()
            .filter_map(|cred| match cred {
                Credential::VerificationKey(h28) => Some(h28.to_hash32_padded()),
                Credential::Script(_) => None,
            })
            .collect();
        tx.body.required_signers.sort_by_key(|h| h.0);
    }

    if tx.era < Era::Dijkstra {
        // Before Dijkstra the wire form is the sorted set of key hashes, so the field
        // mirroring it comes back sorted too.
        tx.body.guards.sort();
    }
    // From Dijkstra `guards` is an `OSet`, written in the order held
    // (`Data/OSet/Strict.hs` L112-113): it is left as generated, unique and unsorted, so a
    // reordering by the encoder stays visible.

    // From Dijkstra the owners of a pool are written as the `Set` they are, and key 24 as the
    // `Map` it is.
    if tx.era >= Era::Dijkstra {
        let subs = &mut tx.body.sub_transactions;
        let sub_certs = subs.iter_mut().flat_map(|sub| &mut sub.certificates);
        for cert in tx.body.certificates.iter_mut().chain(sub_certs) {
            if let Certificate::PoolRegistration(pool) = cert {
                pool.pool_owners.sort();
            }
        }
        tx.body
            .required_top_level_guards
            .sort_by_key(|g| g.0.clone());
    }

    for sub in &mut tx.body.sub_transactions {
        sub.required_top_level_guards.sort_by_key(|g| g.0.clone());
        sub.inputs.sort();
        sub.reference_inputs.sort();
        // #1010: a sub-tx's own witness set goes through the SAME
        // `encode_witness_set_for_era` as the top-level tx's, so its
        // redeemers/plutus_data are canonicalised the identical way (see
        // the comment at the top of this function). `sub.guards` needs no
        // equivalent step here: unlike `tx.body.guards` (which can also
        // arrive as the `required_signers` projection depending on era),
        // a sub-tx's `guards` is the only in-memory view of its own key 14
        // and the generator already produces it unique, in the order the
        // encoder must keep.
        sub.witness_set
            .redeemers
            .sort_by_key(|r| (redeemer_tag_ord(&r.tag), r.index));
        sub.witness_set
            .plutus_data
            .sort_by_cached_key(dugite_serialization::encode_plutus_data);
    }
}

/// Mirrors `dugite_serialization`'s private `redeemer_tag_ord`.
///
/// `RedeemerTag` does not derive `Ord`, and this only needs to be a consistent
/// total order applied to both sides — not the encoder's exact one.
fn redeemer_tag_ord(tag: &RedeemerTag) -> u8 {
    match tag {
        RedeemerTag::Spend => 0,
        RedeemerTag::Mint => 1,
        RedeemerTag::Cert => 2,
        RedeemerTag::Reward => 3,
        RedeemerTag::Vote => 4,
        RedeemerTag::Propose => 5,
        RedeemerTag::Guarding => 6,
    }
}

/// Remove duplicates while preserving first-occurrence order.
///
/// Used for every CBOR `Set`/`OSet`-typed collection the generators build. The
/// decoders enforce uniqueness (`EnforceNoDuplicates`), so a duplicate is
/// rejected before the encoder is ever judged — a permanent false positive
/// rather than a finding. Order is preserved rather than sorted because the
/// `OSet` fields (certificates, proposal procedures) carry load-bearing order,
/// and sorting them was #940.
pub fn dedup_preserving_order<T: PartialEq>(items: Vec<T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Remove duplicates while preserving first-occurrence order, comparing by a
/// PROJECTION of each item rather than the item's own `PartialEq`.
///
/// Needed where the wire-level uniqueness key is narrower than the full
/// value — e.g. a Dijkstra sub-transaction's OMap key is derived from its
/// BODY bytes alone (`witness_set`/`auxiliary_data` are separate elements
/// of the wrapping `[body, wits, auxData]` record), so two generated
/// sub-txs can be UNEQUAL as full `SubTransaction` values yet still collide
/// on the wire key `dedup_preserving_order`'s plain `PartialEq` would miss.
pub fn dedup_preserving_order_by_key<T, K: PartialEq>(
    items: Vec<T>,
    key_fn: impl Fn(&T) -> K,
) -> Vec<T> {
    let mut seen_keys: Vec<K> = Vec::with_capacity(items.len());
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        let key = key_fn(&item);
        if !seen_keys.contains(&key) {
            seen_keys.push(key);
            out.push(item);
        }
    }
    out
}

/// Clear the wire-bytes caches on a single output.
fn clear_output_caches(output: &mut TransactionOutput) {
    output.raw_cbor = None;
    if let OutputDatum::InlineDatum { raw_cbor, .. } = &mut output.datum {
        *raw_cbor = None;
    }
    if let Some(ScriptRef::NativeScript { raw_cbor, .. }) = &mut output.script_ref {
        *raw_cbor = None;
    }
}

impl Gen<'_> {
    /// A pre-Conway update proposal — transaction body key 6.
    ///
    /// This field had NO encoder arm while Shelley, Alonzo and Babbage all
    /// decoded it, so a pre-Conway transaction carrying one re-encoded into a
    /// body missing key 6 and changed its own transaction id. Found by this
    /// generator's sibling target; the fix is in `encode_update_proposal`.
    ///
    /// `era` is the ENCLOSING transaction's era (always < `Era::Conway` — the
    /// only callers gate on `pre_conway`). Issue #1013: the embedded PPU's
    /// valid key set is now era-gated at the sub-era level (Shelley/Allegra/
    /// Mary vs Alonzo vs Babbage genuinely differ), so this must generate the
    /// SAME sub-era's shape the containing body claims — a Shelley body
    /// carrying an Alonzo-shaped update (e.g. `cost_models`) is a shape the
    /// real decoder now rejects, which would be a permanent false positive.
    pub fn update_proposal(&mut self, era: Era) -> UpdateProposal {
        let shape = PpuShape::for_era(era);
        let n = self.collection_len(6).max(1);
        let mut proposed_updates = Vec::new();
        for _ in 0..n {
            // `genesishash` is bstr(28) on the wire; the decoder stores it via
            // `Hash28::to_hash32_padded`, so a full-width Hash32 would come
            // back truncated.
            proposed_updates.push((self.hash28().to_hash32_padded(), self.ppu_for(shape)));
        }
        // Keyed by genesis hash on the wire — duplicates collapse.
        let mut seen = Vec::new();
        proposed_updates.retain(|(hash, _)| {
            if seen.contains(hash) {
                false
            } else {
                seen.push(*hash);
                true
            }
        });
        UpdateProposal {
            proposed_updates,
            epoch: self.u64(),
        }
    }

    /// A Dijkstra sub-transaction (body key 23).
    ///
    /// #1010 extended `SubTransaction` from 7 fields to the full
    /// `DijkstraSubTxBodyRaw` set (certs/withdrawals/mint/script_data_hash/
    /// guards/network_id/voting_procedures/proposal_procedures/
    /// treasury_value/donation/direct_deposits/account_balance_intervals)
    /// plus its own independent `witness_set`/`auxiliary_data` (a sub-tx has
    /// its OWN `dstWits`, never the parent's). Every one of those is
    /// generated here, reusing the SAME generator methods/blocks the
    /// top-level `transaction()` uses for the identically-shaped body
    /// field — not defaulted. A sub-tx is always Dijkstra-context (it has
    /// no meaning in any other era), so unlike `transaction()` there is no
    /// era gating to thread through `certificate_for`/`witness_set_for`/
    /// `auxiliary_data_for`: they are called with `Era::Dijkstra`
    /// unconditionally.
    pub fn sub_transaction(&mut self) -> SubTransaction {
        let inputs = self.collection_len(8);
        let outputs = self.collection_len(8);
        let ref_inputs = self.collection_len(4);
        let certs = self.collection_len(6);
        let withdrawal_count = self.collection_len(6);
        let mint_policies = self.collection_len(3);
        let voters = self.collection_len(3);
        let proposals = self.collection_len(3);
        let balance_interval_count = self.collection_len(4);
        let direct_deposit_count = self.collection_len(4);
        let guard_count = self.collection_len(8);

        let mut input_set: Vec<TransactionInput> = (0..inputs).map(|_| self.tx_input()).collect();
        input_set.sort();
        input_set.dedup();
        let mut ref_input_set: Vec<TransactionInput> =
            (0..ref_inputs).map(|_| self.tx_input()).collect();
        ref_input_set.sort();
        ref_input_set.dedup();

        // `certificates` / `proposal_procedures` are OSet (order preserving,
        // no sort — mirrors `transaction()`'s cert_set/proposal_set).
        let mut cert_set: Vec<Certificate> = Vec::new();
        for _ in 0..certs {
            let cert = self.certificate_for(Era::Dijkstra);
            if !cert_set.contains(&cert) {
                cert_set.push(cert);
            }
        }
        let mut proposal_set: Vec<ProposalProcedure> = Vec::new();
        for _ in 0..proposals {
            let proposal = self.proposal_procedure();
            if !proposal_set.contains(&proposal) {
                proposal_set.push(proposal);
            }
        }

        let mut withdrawals = BTreeMap::new();
        for _ in 0..withdrawal_count {
            withdrawals.insert(self.reward_account(), self.lovelace());
        }

        let mut mint: BTreeMap<PolicyId, BTreeMap<AssetName, i64>> = BTreeMap::new();
        for _ in 0..mint_policies {
            let policy = self.hash28();
            let asset_count = self.collection_len(8);
            let mut inner: BTreeMap<AssetName, i64> = BTreeMap::new();
            for _ in 0..asset_count {
                let quantity = match self.u64() as i64 {
                    0 => 1,
                    other => other,
                };
                inner.insert(AssetName(self.bytes(32)), quantity);
            }
            if !inner.is_empty() {
                mint.insert(policy, inner);
            }
        }

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        for _ in 0..voters {
            let voter = self.voter();
            let n = self.collection_len(3).max(1);
            let mut inner = BTreeMap::new();
            for _ in 0..n {
                inner.insert(self.gov_action_id(), self.voting_procedure());
            }
            voting_procedures.insert(voter, inner);
        }

        let mut balance_intervals: Vec<(Vec<u8>, AccountBalanceInterval)> = Vec::new();
        for _ in 0..balance_interval_count {
            // At least one bound MUST be Some — the decoder rejects
            // `[null, null]`, so generating it would be a false positive.
            let (lower, upper) = match self.choice(3) {
                0 => (Some(self.lovelace()), None),
                1 => (None, Some(self.lovelace())),
                _ => (Some(self.lovelace()), Some(self.lovelace())),
            };
            balance_intervals.push((
                self.reward_account(),
                AccountBalanceInterval {
                    lower,
                    upper,
                    exact: None,
                },
            ));
        }
        // A Haskell `Map AccountAddress _`: unique keys, ledger order.
        balance_intervals = into_ledger_ordered_accounts(balance_intervals);

        let mut direct_deposits: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        for _ in 0..direct_deposit_count {
            direct_deposits.insert(self.reward_account(), self.lovelace());
        }

        // An `OSet`: unique, in the order drawn. The encoder must keep that order.
        let guard_set: Vec<Credential> =
            dedup_preserving_order((0..guard_count).map(|_| self.credential()).collect());

        SubTransaction {
            // Recomputed by the decoder from the sub-body's own bytes, so the
            // generated value is irrelevant and is normalised out before
            // comparison.
            tx_id: Default::default(),
            inputs: input_set,
            outputs: (0..outputs).map(|_| self.tx_output()).collect(),
            ttl: self.chance(160).then(|| SlotNo(self.u64())),
            certificates: cert_set,
            withdrawals,
            validity_interval_start: self.chance(160).then(|| SlotNo(self.u64())),
            mint,
            script_data_hash: self.chance(160).then(|| self.hash32()),
            guards: guard_set,
            network_id: self.chance(128).then(|| self.byte() & 1),
            reference_inputs: ref_input_set,
            voting_procedures,
            proposal_procedures: proposal_set,
            treasury_value: self.chance(128).then(|| self.lovelace()),
            donation: self.chance(128).then(|| self.positive_lovelace()),
            direct_deposits,
            account_balance_intervals: balance_intervals,
            required_top_level_guards: self.required_top_level_guards(),
            auxiliary_data_hash: self.chance(160).then(|| self.hash32()),
            witness_set: self.witness_set_for(Era::Dijkstra),
            auxiliary_data: self
                .chance(160)
                .then(|| self.auxiliary_data_for(Era::Dijkstra)),
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }
}
