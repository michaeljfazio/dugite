//! Iterative native-script (Allegra `Timelock` / Shelley `MultiSig`) decoder.
//!
//! Haskell decodes a native script with plain recursion and no depth limit:
//!
//! ```haskell
//! -- eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:235-245
//! --   (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5)
//! instance Era era => DecCBOR (Annotator (TimelockRaw era)) where
//!   decCBOR = decode (Summands "TimelockRaw" decRaw)
//!     where
//!       decRaw 0 = Ann (SumD TimelockSignature <! From)
//!       decRaw 1 = Ann (SumD TimelockAllOf) <*! D (sequence <$> decCBOR)
//!       decRaw 2 = Ann (SumD TimelockAnyOf) <*! D (sequence <$> decCBOR)
//!       decRaw 3 = Ann (SumD TimelockMOf) <*! Ann From <*! D (sequence <$> decCBOR)
//!       decRaw 4 = Ann (SumD TimelockTimeStart <! From)
//!       decRaw 5 = Ann (SumD TimelockTimeExpire <! From)
//!
//! -- eras/shelley/impl/src/Cardano/Ledger/Shelley/Scripts.hs:264-277
//! instance Era era => DecCBOR (Annotator (MultiSigRaw era)) where
//!   decCBOR = decodeRecordSum "MultiSig" $ \case
//!     0 -> (,) 2 . pure . MultiSigSignature . KeyHash <$> decCBOR
//!     1 -> do { multiSigs <- sequence <$> decCBOR; pure (2, MultiSigAllOf <$> multiSigs) }
//!     ...
//! ```
//!
//! Neither decoder bounds the depth; the only limit is the transaction size
//! (`maxTxSize`, 16,384 bytes on mainnet, so about 5,000 levels of
//! `[1, [[1, [ ... ]]]]`). GHC's stack grows on the heap. A recursive Rust decoder
//! overflows a 2 MiB tokio worker at about 650 levels (about 2 KB of CBOR), before any
//! validation runs, and a depth cap would reject scripts the reference node accepts.
//!
//! This decoder keeps the open containers on the explicit stack of
//! [`read_tree`](crate::decode::tree::read_tree) instead, so native stack use is
//! constant, and every open level reserves a small FIXED number of slots, so the live
//! allocation is linear in the input.

use crate::decode::reader::Reader;
use crate::decode::tree::{read_tree, Frame, Open};
use crate::error::SerializationError;
use dugite_primitives::hash::Hash28;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::NativeScript;

/// Which era family's grammar to apply.
///
/// Every dialect checks the outer sum record's size (`decodeRecordSum`'s `matchSize`):
/// Haskell has ONE decoder per script type and no era or protocol-version branch around
/// it, so there is no era in which a definite array may declare a size other than the
/// constructor's element count. The dialects differ only in the tag set.
///
/// ```haskell
/// -- libs/cardano-ledger-binary/.../Decoding/Decoder.hs (f649f975)
/// decodeRecordSum name decoder = snd <$> do
///   decodeListLike name (decodeWord >>= decoder) $ \(size, _) n ->
///     matchSize (Text.pack "Sum " <> name) size n
/// ```
///
/// `Allegra`'s `Timelock` decodes through `Summands`, which is `decodeRecordSum`
/// (`Decoding/Coders.hs:479,514`), so Allegra through Conway share one grammar.
///
/// Tag 6 is gated on the ERA, not on the protocol version inside an era. Conway's
/// `NativeScript ConwayEra = Timelock ConwayEra` (`Conway/Scripts.hs:74`) decodes through
/// Allegra's `TimelockRaw`, whose `decRaw n = Invalid n` rejects every tag above 5 at
/// every Conway protocol version. Only `DijkstraNativeScriptRaw`
/// (`Dijkstra/Scripts.hs:270-293`, `6 -> DijkstraRequireGuard`) accepts it, and it has no
/// version branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dialect {
    /// Shelley `MultiSig` (`Shelley/Scripts.hs:264-277`): tags 0-3 only
    /// (`k -> invalidKey k`).
    Shelley,
    /// Allegra through Conway `Timelock`: tags 0-5. Tag 6 is a decode error.
    Allegra,
    /// Dijkstra and later: the `Allegra` rules plus tag 6 (`RequireGuard`).
    Dijkstra,
}

impl Dialect {
    /// The dialect that decodes a native script of `era`.
    pub(crate) fn for_era(era: dugite_primitives::era::Era) -> Self {
        use dugite_primitives::era::Era;
        match era {
            Era::Byron | Era::Shelley => Dialect::Shelley,
            Era::Dijkstra => Dialect::Dijkstra,
            _ => Dialect::Allegra,
        }
    }
}

/// The constructor of an open container: its tag and (for `RequireMOf`) threshold.
#[derive(Clone, Copy)]
pub(crate) struct Kind {
    disc: u64,
    threshold: i64,
}

fn read_keyhash(r: &mut Reader<'_>) -> Result<NativeScript, SerializationError> {
    let bytes = r.read_bytes_cow()?;
    let h28 = Hash28::try_from(&*bytes).map_err(|_| SerializationError::InvalidLength {
        expected: 28,
        got: bytes.len(),
    })?;
    Ok(NativeScript::ScriptPubkey(h28.to_hash32_padded()))
}

/// Close the outer sum record of a node whose body has been read.
fn close_record(
    r: &mut Reader<'_>,
    declared: Option<u64>,
    size: u64,
) -> Result<(), SerializationError> {
    r.close_sum_record(declared, size)
}

/// Read one native script, of any nesting depth, without recursion.
pub(crate) fn read_native_script(
    r: &mut Reader<'_>,
    dialect: Dialect,
) -> Result<NativeScript, SerializationError> {
    read_tree(
        r,
        |r| open_native_script(r, dialect),
        |kind, items| match kind.disc {
            1 => NativeScript::ScriptAll(items),
            2 => NativeScript::ScriptAny(items),
            // `finish` is only called for the three container constructors.
            _ => NativeScript::ScriptNOfK(kind.threshold, items),
        },
    )
}

/// Read one native-script head: a complete leaf, or the header of a container
/// (`all` / `any` / `n of k`) whose children the driver then reads.
fn open_native_script(
    r: &mut Reader<'_>,
    dialect: Dialect,
) -> Result<Open<NativeScript, Kind>, SerializationError> {
    // OUTER ARRAY: definite- AND indefinite-length, as `decodeRecordSum` ->
    // `decodeListLenOrIndef` accepts both (issue #862).
    let arr_len = r.read_array_header()?;
    let disc = r.read_uint()?;
    match disc {
        0 => {
            let leaf = read_keyhash(r)?;
            close_record(r, arr_len, 2)?;
            Ok(Open::Leaf(leaf))
        }
        1..=3 => {
            let threshold = if disc == 3 {
                r.read_native_script_threshold()?
            } else {
                0
            };
            let size = if disc == 3 { 3 } else { 2 };
            // A definite outer array must declare exactly `size` elements. Checked
            // up front: the children cannot change the verdict.
            if let Some(n) = arr_len {
                if n != size {
                    return Err(SerializationError::CborDecode(format!(
                        "sum record: declared array({n}) but the constructor has {size} elements"
                    )));
                }
            }
            // The children: `[* native_script]`, definite or indefinite.
            let declared = r.read_array_header()?;
            // An indefinite OUTER array is closed by a break once the children are done.
            Ok(Open::Branch(Frame::new(
                Kind { disc, threshold },
                false,
                declared,
                arr_len.is_none(),
            )))
        }
        4 if dialect != Dialect::Shelley => {
            let slot = r.read_uint()?;
            close_record(r, arr_len, 2)?;
            Ok(Open::Leaf(NativeScript::InvalidBefore(SlotNo(slot))))
        }
        5 if dialect != Dialect::Shelley => {
            let slot = r.read_uint()?;
            close_record(r, arr_len, 2)?;
            Ok(Open::Leaf(NativeScript::InvalidHereafter(SlotNo(slot))))
        }
        6 if dialect == Dialect::Dijkstra => {
            // Dijkstra only: `DijkstraRequireGuard credential`,
            // `array(2) [uint 6, [type, hash28]]`. Issue #475 Phase 3.5. Every earlier
            // era rejects it in the arm below, as `TimelockRaw`'s `decRaw n = Invalid n`
            // does.
            let cred = crate::decode::era_conway::read_stake_credential(r)?;
            close_record(r, arr_len, 2)?;
            Ok(Open::Leaf(NativeScript::RequireGuard(cred)))
        }
        other => Err(SerializationError::CborDecode(match dialect {
            Dialect::Dijkstra => format!(
                "native_script: unknown type {other} (DijkstraNativeScriptRaw not a valid key: {other})"
            ),
            Dialect::Shelley => format!(
                "native_script: unknown type {other} (MultiSig not a valid key: {other})"
            ),
            _ => format!(
                "native_script: unknown type {other} (TimelockRaw not a valid key: {other})"
            ),
        })),
    }
}
