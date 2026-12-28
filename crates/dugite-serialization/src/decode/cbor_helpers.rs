//! Pallas-free byte-level helpers for walking outer Cardano block CBOR.
//!
//! These helpers measure / extract pieces of a Cardano block envelope without
//! decoding the full block. They were previously hosted in `crate::multi_era`
//! alongside the legacy decoder; M6 cutover moves them here as
//! `crate::multi_era` is deleted.
//!
//! Used by:
//! - [`crate::extract_block_identity`] (mithril import) for slot/block-no probes
//! - Storage layer for body-size checks before disk write
//! - The BBODY ledger rule (`validate_block_body_hash`) for per-component bytes
//!
//! All helpers delegate to the byte-exact
//! [`crate::haskell_snapshot::cbor_utils::skip_cbor_value`] primitive, which has
//! been validated against the Haskell cardano-node CBOR encoder.

/// The storage tag of a Dijkstra block.
const DIJKSTRA_TAG: u64 = 8;

/// Read one CBOR head at the start of `buf`: `(major type, argument, head length)`.
///
/// `argument` is `None` for an indefinite-length head (`info == 31`). Every head width
/// cborg accepts is handled (`info` 0-23, 24, 25, 26, 27 -> 1, 2, 3, 5, 9 bytes), so a block
/// whose array or era-tag head is non-minimal (`9b 0000000000000005`) walks like any other.
fn read_head(buf: &[u8]) -> Option<(u8, Option<u64>, usize)> {
    let first = *buf.first()?;
    let major = first >> 5;
    let info = first & 0x1f;
    let width = match info {
        0..=23 => return Some((major, Some(info as u64), 1)),
        24 => 1usize,
        25 => 2,
        26 => 4,
        27 => 8,
        31 => return Some((major, None, 1)),
        _ => return None,
    };
    let arg = buf.get(1..1 + width)?;
    let mut v = 0u64;
    for b in arg {
        v = (v << 8) | u64::from(*b);
    }
    Some((major, Some(v), 1 + width))
}

/// The byte layout of a Shelley+ block: `[era_tag, [header, c_0, ..., c_{N-1}]]`.
///
/// Returns `(first_component_offset, component_spans)` with each span as `(start, end)`
/// into `raw_cbor`, or `None` for Byron/EBB blocks and any structure that is not this shape.
/// The inner array may be definite (any head width) or indefinite: Haskell decodes the block
/// with `decodeRecordNamed "Block"` (`decodeListLenOrIndef`) and hashes the ORIGINAL bytes of
/// each segment (`withSlice` / `hashAlonzoSegWits`), so an indefinite block array is hashed
/// over exactly the same component slices.
///
/// # Where a structural walk is not exact
///
/// The component spans are measured by a structural walk (cheap, and it needs no era). A
/// structural walk is exact EXCEPT where a value contains a `RecD` record in its indefinite
/// form: below decoder version 12 that is `9f ff <fields>`, an empty array followed by
/// sibling fields (see `Reader::read_recd_header`), so the walk ends the record, and then the
/// enclosing component, early. Such a record is by construction an empty indefinite array, so
/// a walk that met none (`skip_cbor_value_flagged`) is exact; a walk that did is discarded and
/// the components are measured by the typed era decoder instead
/// ([`typed_block_components`]), which is what Haskell's `withSlice` spans correspond to.
fn locate_block_components(raw_cbor: &[u8]) -> Option<(usize, Vec<(usize, usize)>)> {
    let mut ambiguous = false;
    let structural = locate_block_components_structural(raw_cbor, &mut ambiguous);
    if ambiguous {
        // The structural answer cannot be trusted, in either direction (it may have
        // truncated a component, or failed on the stray sibling fields): only the typed
        // decoder's answer stands. There is no fallback to spans known to be wrong.
        return typed_block_components(raw_cbor);
    }
    structural
}

/// The typed measure of a Shelley-or-later block's body components: the era decoder's own
/// positions, so a `RecD` in its `9f ff` form is measured exactly as Haskell consumes it.
fn typed_block_components(raw_cbor: &[u8]) -> Option<(usize, Vec<(usize, usize)>)> {
    use crate::decode::block::{decode_block_envelope, EraTag};
    use crate::decode::reader::Reader;
    use crate::decode::{era_alonzo, era_babbage, era_conway, era_shelley};
    use dugite_primitives::era::Era;

    let mut r = Reader::new(raw_cbor);
    let (era_tag, inner) = decode_block_envelope(&mut r).ok()?;
    let inner_off = raw_cbor.len().checked_sub(inner.len())?;
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let sh = era_shelley::DecodeMode::Minimal;
    let az = era_alonzo::DecodeMode::Minimal;
    match era_tag {
        EraTag::Shelley => {
            era_shelley::decode_shelley_block_spans(inner, sh, Some(&mut spans)).ok()?;
        }
        EraTag::Allegra => {
            era_alonzo::decode_alonzo_family_block_spans(
                inner,
                Era::Allegra,
                false,
                az,
                Some(&mut spans),
            )
            .ok()?;
        }
        EraTag::Mary => {
            era_alonzo::decode_alonzo_family_block_spans(
                inner,
                Era::Mary,
                false,
                az,
                Some(&mut spans),
            )
            .ok()?;
        }
        EraTag::Alonzo => {
            era_alonzo::decode_alonzo_family_block_spans(
                inner,
                Era::Alonzo,
                true,
                az,
                Some(&mut spans),
            )
            .ok()?;
        }
        EraTag::Babbage => {
            era_babbage::decode_babbage_block_spans(inner, az, Some(&mut spans)).ok()?;
        }
        EraTag::Conway => {
            era_conway::decode_conway_block_spans(inner, sh, Some(&mut spans)).ok()?;
        }
        // A structural walk is exact at decoder version 12, so a Dijkstra block gets here only
        // when the walk failed.
        EraTag::Dijkstra | EraTag::ByronMain | EraTag::ByronEbb | EraTag::Unknown(_) => {
            return None
        }
    }
    let body_start = spans.first()?.0 + inner_off;
    Some((
        body_start,
        spans
            .into_iter()
            .map(|(a, b)| (a + inner_off, b + inner_off))
            .collect(),
    ))
}

fn locate_block_components_structural(
    raw_cbor: &[u8],
    ambiguous: &mut bool,
) -> Option<(usize, Vec<(usize, usize)>)> {
    use crate::haskell_snapshot::cbor_utils::skip_cbor_value_flagged;
    let mut skip_cbor_value = |buf: &[u8]| -> Result<usize, crate::error::SerializationError> {
        let (n, empty_indefinite) = skip_cbor_value_flagged(buf);
        // set before the fallible step: a failing walk has still met the `9f ff`
        *ambiguous |= empty_indefinite;
        n
    };

    // Outer array: [era_tag, inner_block] -- the HFC envelope is a DEFINITE array(2).
    let (major, len, mut off) = read_head(raw_cbor)?;
    if major != 4 || len != Some(2) {
        return None;
    }

    // Era tag (a uint, any head width): Byron main/EBB (0, 1) have no body hash.
    let (era_major, era_val, _) = read_head(raw_cbor.get(off..)?)?;
    if era_major != 0 || era_val? <= 1 {
        return None;
    }
    // `[header, body]`: the block body is one item, over which the body hash is taken.
    let dijkstra = era_val == Some(DIJKSTRA_TAG);
    off += skip_cbor_value(raw_cbor.get(off..)?).ok()?;

    // Inner array: [header, c_0, ..., c_{N-1}]
    let (inner_major, inner_len, hdr_bytes) = read_head(raw_cbor.get(off..)?)?;
    if inner_major != 4 {
        return None;
    }
    off += hdr_bytes;

    // Skip the header (index 0)
    off += skip_cbor_value(raw_cbor.get(off..)?).ok()?;

    let body_start = off;
    let mut spans = Vec::new();
    match inner_len {
        Some(n) => {
            // Shelley to Conway blocks have 4 or 5 elements; fewer is not a block.
            if (dijkstra && n != 2) || (!dijkstra && n < 4) {
                return None;
            }
            for _ in 0..(n - 1) {
                let size = skip_cbor_value(raw_cbor.get(off..)?).ok()?;
                spans.push((off, off + size));
                off += size;
            }
        }
        None => {
            // Indefinite: components up to the break byte.
            loop {
                if *raw_cbor.get(off)? == 0xff {
                    break;
                }
                let size = skip_cbor_value(raw_cbor.get(off..)?).ok()?;
                spans.push((off, off + size));
                off += size;
            }
            if (dijkstra && spans.len() != 1) || (!dijkstra && spans.len() < 3) {
                return None;
            }
        }
    }
    if dijkstra {
        // Every record is read field by field at decoder version 12, so `9f ff` is what it
        // looks like: an empty list.
        *ambiguous = false;
    }
    Some((body_start, spans))
}

/// The `(start, end)` offsets of the header within a raw `[era, [header, ..]]` block: the exact
/// original header bytes, as ChainSync serves them and the immutable index records them.
///
/// A structural walk is exact unless the header contains an empty indefinite array, which a
/// break-first `RecD` (the Praos header and header body: `9f ff <fields>`) always is; then the
/// typed era decoder says where the header ends. Returns `None` for input that is not a block.
pub fn block_header_span(raw_cbor: &[u8]) -> Option<(usize, usize)> {
    use crate::haskell_snapshot::cbor_utils::skip_cbor_value_flagged;
    let (major, len, mut off) = read_head(raw_cbor)?;
    if major != 4 || len != Some(2) {
        return None;
    }
    let (era_major, era_tag, _) = read_head(raw_cbor.get(off..)?)?;
    if era_major != 0 {
        return None;
    }
    let (n, _) = skip_cbor_value_flagged(raw_cbor.get(off..)?);
    off += n.ok()?;
    let (inner_major, _, hdr_bytes) = read_head(raw_cbor.get(off..)?)?;
    if inner_major != 4 {
        return None;
    }
    off += hdr_bytes;
    let (walked, ambiguous) = skip_cbor_value_flagged(raw_cbor.get(off..)?);
    if !ambiguous || era_tag == Some(DIJKSTRA_TAG) {
        return walked.ok().map(|n| (off, off + n));
    }
    typed_block_header_span(raw_cbor)
}

/// The typed measure of a Shelley-or-later block's header.
fn typed_block_header_span(raw_cbor: &[u8]) -> Option<(usize, usize)> {
    use crate::decode::block::{decode_block_envelope, EraTag};
    use crate::decode::raw::KeepRaw;
    use crate::decode::reader::Reader;
    use crate::decode::{era_alonzo, era_babbage, era_conway, era_shelley};
    use dugite_primitives::era::Era;

    let mut r = Reader::new(raw_cbor);
    let (era_tag, inner) = decode_block_envelope(&mut r).ok()?;
    let inner_off = raw_cbor.len().checked_sub(inner.len())?;
    let era = match era_tag {
        EraTag::Shelley => Era::Shelley,
        EraTag::Allegra => Era::Allegra,
        EraTag::Mary => Era::Mary,
        EraTag::Alonzo => Era::Alonzo,
        EraTag::Babbage => Era::Babbage,
        EraTag::Conway => Era::Conway,
        // Only when the walk failed, as in `typed_block_components`.
        EraTag::Dijkstra | EraTag::ByronMain | EraTag::ByronEbb | EraTag::Unknown(_) => {
            return None
        }
    };
    let mut r = Reader::for_era(inner, era);
    r.read_array_header().ok()?;
    let start = r.position();
    match era {
        Era::Shelley => {
            KeepRaw::parse_with(&mut r, era_shelley::decode_shelley_header_inner).ok()?;
        }
        Era::Allegra | Era::Mary | Era::Alonzo => {
            KeepRaw::parse_with(&mut r, era_alonzo::decode_alonzo_header_inner).ok()?;
        }
        Era::Babbage => {
            KeepRaw::parse_with(&mut r, era_babbage::decode_babbage_header_inner).ok()?;
        }
        _ => {
            KeepRaw::parse_with(&mut r, era_conway::decode_conway_header_inner).ok()?;
        }
    }
    Some((inner_off + start, inner_off + r.position()))
}

/// Compute the actual block body size from raw block CBOR bytes.
///
/// Cardano Shelley+ blocks are serialized as `(era_tag, [header, tx_bodies,
/// witness_sets, aux_data_map, invalid_txs])`.  The header's `block_body_size`
/// field records the total serialized byte count of the 4 body components
/// (indices 1..4 of the inner array).
///
/// This function parses the CBOR structure to measure those 4 components from
/// the original wire bytes, giving a byte-exact value that can be compared
/// against the header claim for the BBODY ledger rule.
///
/// Returns `None` for Byron/EBB blocks (which have no body_size header field)
/// or if the CBOR structure is unexpected.
pub fn compute_block_body_size_from_cbor(raw_cbor: &[u8]) -> Option<u64> {
    let (body_start, spans) = locate_block_components(raw_cbor)?;
    let end = spans.last()?.1;
    Some((end - body_start) as u64)
}

/// Extract the raw CBOR bytes of the block body from a full block CBOR buffer.
///
/// The Cardano wire format is `[era_tag, [header, tx_bodies, witnesses, aux_data,
/// invalid_txs]]`.  The block body hash (`header.body_hash`) is
/// `blake2b_256(body_bytes)` where `body_bytes` is the concatenation of the
/// serialized body components (indices 1..N-1 of the inner array, i.e.
/// everything except the header at index 0).
///
/// This matches Haskell's `mkOriginalBlockBodyHashed` in
/// `Ouroboros.Consensus.Shelley.Ledger.Block`.
///
/// Returns `None` for Byron/EBB blocks (which have no `body_hash` header field)
/// or if the CBOR structure is not parseable.
///
/// Issue #545 E5: used to wire body-hash verification into `apply_fetched_block`.
pub fn extract_block_body_cbor(raw_cbor: &[u8]) -> Option<&[u8]> {
    let (body_start, spans) = locate_block_components(raw_cbor)?;
    let end = spans.last()?.1;
    Some(&raw_cbor[body_start..end])
}

/// Extract the raw CBOR bytes of each individual block-body component.
///
/// The Cardano wire format is `[era_tag, [header, c_0, c_1, ..., c_{N-1}]]`.
/// Returns a `Vec` of slices, one per component, in the order they appear on
/// the wire. The exact component count depends on the era:
///
/// - Shelley/Allegra/Mary (`inner_len == 4`): 3 components — `tx_bodies`,
///   `tx_witness_sets`, `auxiliary_data_set`.
/// - Alonzo and later (`inner_len == 5`): 4 components — `tx_bodies`,
///   `tx_witness_sets`, `auxiliary_data_set`, `invalid_transactions`.
///
/// Each slice covers the byte range of one component, exactly as encoded in
/// `raw_cbor` (no copying, no re-serialization). These are the byte ranges
/// used as input to `bbHash` — see Haskell `Cardano.Ledger.Alonzo.BlockBody`
/// (`hashAlonzoSegWits` / `txSeqBodyBytes`).
///
/// Returns `None` for Byron/EBB blocks (no `body_hash` to verify) or any
/// CBOR structure that doesn't match the expected `[tag, [header, ...]]`
/// shape.
///
/// Issue #550 E5: per-component view used by `validate_block_body_hash` to
/// match the Haskell `bbHash` algorithm exactly.
pub fn extract_block_body_components(raw_cbor: &[u8]) -> Option<Vec<&[u8]>> {
    let (_, spans) = locate_block_components(raw_cbor)?;
    Some(spans.into_iter().map(|(a, b)| &raw_cbor[a..b]).collect())
}

#[cfg(test)]
mod tests {
    //! Error-path coverage for the byte-level block-body walkers.
    //!
    //! Real-block happy-path coverage lives in `tests/real_blocks.rs`; this
    //! module focuses on the structural rejection branches that aren't hit
    //! by valid wire-format input.
    use super::*;

    // ── compute_block_body_size_from_cbor ────────────────────────────────────

    #[test]
    fn compute_body_size_empty_is_none() {
        assert_eq!(compute_block_body_size_from_cbor(&[]), None);
    }

    #[test]
    fn compute_body_size_non_array_is_none() {
        // 0x00 is uint(0), not an array.
        assert_eq!(compute_block_body_size_from_cbor(&[0x00]), None);
        // 0xa1 is map(1).
        assert_eq!(compute_block_body_size_from_cbor(&[0xa1]), None);
    }

    #[test]
    fn compute_body_size_outer_len_not_two_is_none() {
        // 0x83 = array(3) — must be array(2).
        assert_eq!(
            compute_block_body_size_from_cbor(&[0x83, 0x00, 0x00, 0x00]),
            None
        );
        // 0x81 = array(1).
        assert_eq!(compute_block_body_size_from_cbor(&[0x81, 0x00]), None);
    }

    #[test]
    fn compute_body_size_outer_len_24_form() {
        // 0x98 = array(info=24), needs 1 follow-on byte for the length. Truncated.
        assert_eq!(compute_block_body_size_from_cbor(&[0x98]), None);
        // Valid form with length 2, but no body — should ultimately fail later.
        // We pass [0x98, 0x02] then garbage; the function must return None, not panic.
        assert_eq!(compute_block_body_size_from_cbor(&[0x98, 0x02]), None);
    }

    #[test]
    fn compute_body_size_outer_len_invalid_info() {
        // 0x9b = array with 8-byte length — function only supports info<=24. Returns None.
        assert_eq!(
            compute_block_body_size_from_cbor(&[0x9b, 0, 0, 0, 0, 0, 0, 0, 2]),
            None
        );
    }

    #[test]
    fn compute_body_size_byron_main_is_none() {
        // [array(2), uint(0)=Byron, ...] → era_tag <= 1 → None.
        assert_eq!(compute_block_body_size_from_cbor(&[0x82, 0x00, 0x80]), None);
    }

    #[test]
    fn compute_body_size_byron_ebb_is_none() {
        // era_tag = 1 → None
        assert_eq!(compute_block_body_size_from_cbor(&[0x82, 0x01, 0x80]), None);
    }

    #[test]
    fn compute_body_size_era_tag_not_uint_is_none() {
        // 0x82 array(2), then 0x40 = bstr("") — wrong major.
        assert_eq!(compute_block_body_size_from_cbor(&[0x82, 0x40]), None);
    }

    #[test]
    fn compute_body_size_inner_not_array_is_none() {
        // [array(2), uint(2)=Shelley, uint(0)] — inner must be an array.
        assert_eq!(compute_block_body_size_from_cbor(&[0x82, 0x02, 0x00]), None);
    }

    #[test]
    fn compute_body_size_inner_too_short_is_none() {
        // [array(2), uint(2)=Shelley, array(3)] — need >= 4 elements.
        assert_eq!(
            compute_block_body_size_from_cbor(&[0x82, 0x02, 0x83, 0x00, 0x00, 0x00]),
            None
        );
    }

    #[test]
    fn compute_body_size_era_tag_24_form() {
        // era_tag encoded with info=24 (one follow-on byte), value 0x05 = Babbage.
        // Inner is array(4) [header, c0, c1, c2] of empty arrays. The header
        // (index 0) is not counted; the 3 body components are 1 byte each.
        let cbor = [0x82, 0x18, 0x05, 0x84, 0x80, 0x80, 0x80, 0x80];
        assert_eq!(compute_block_body_size_from_cbor(&cbor), Some(3));
    }

    #[test]
    fn compute_body_size_truncated_inner_is_none() {
        // [array(2), uint(2)=Shelley, array(info=24)] without follow-on length.
        assert_eq!(compute_block_body_size_from_cbor(&[0x82, 0x02, 0x98]), None);
    }

    /// A structural walk that met `9f ff` is not trusted: when the typed decoder cannot measure
    /// the block either, there is no answer, not the (possibly truncated) structural one.
    #[test]
    fn components_fail_instead_of_falling_back_to_ambiguous_spans() {
        // [Shelley, [header=7, bodies=9f ff, witnesses=[], aux={}]]: structurally complete
        let cbor = [0x82, 0x02, 0x84, 0x07, 0x9f, 0xff, 0x80, 0xa0];
        assert!(extract_block_body_components(&cbor).is_none());
        assert!(compute_block_body_size_from_cbor(&cbor).is_none());
        // the same shape without the empty indefinite array still measures
        let plain = [0x82, 0x02, 0x84, 0x07, 0x80, 0x80, 0xa0];
        assert_eq!(extract_block_body_components(&plain).unwrap().len(), 3);
    }

    // ── extract_block_body_cbor ───────────────────────────────────────────────

    #[test]
    fn extract_body_empty_is_none() {
        assert!(extract_block_body_cbor(&[]).is_none());
    }

    #[test]
    fn extract_body_non_array_is_none() {
        assert!(extract_block_body_cbor(&[0x00]).is_none());
    }

    #[test]
    fn extract_body_outer_len_not_two_is_none() {
        assert!(extract_block_body_cbor(&[0x83, 0x00, 0x00, 0x00]).is_none());
    }

    #[test]
    fn extract_body_outer_info_unsupported() {
        assert!(extract_block_body_cbor(&[0x9b, 0, 0, 0, 0, 0, 0, 0, 2]).is_none());
    }

    #[test]
    fn extract_body_byron_is_none() {
        // era_tag 0 and 1 both skip the body-hash path.
        assert!(extract_block_body_cbor(&[0x82, 0x00, 0x80]).is_none());
        assert!(extract_block_body_cbor(&[0x82, 0x01, 0x80]).is_none());
    }

    #[test]
    fn extract_body_era_tag_wrong_major_is_none() {
        // 0x40 = bstr.
        assert!(extract_block_body_cbor(&[0x82, 0x40]).is_none());
    }

    #[test]
    fn extract_body_era_tag_info_unsupported() {
        // 0x19 = uint(info=25, two follow-on bytes) — function only handles info<=24.
        assert!(extract_block_body_cbor(&[0x82, 0x19, 0x00, 0x05]).is_none());
    }

    #[test]
    fn extract_body_inner_not_array_is_none() {
        assert!(extract_block_body_cbor(&[0x82, 0x02, 0x00]).is_none());
    }

    #[test]
    fn extract_body_inner_too_short_is_none() {
        assert!(extract_block_body_cbor(&[0x82, 0x02, 0x83, 0x00, 0x00, 0x00]).is_none());
    }

    #[test]
    fn extract_body_inner_info_unsupported() {
        // inner array with info=25 (two follow-on bytes).
        assert!(extract_block_body_cbor(&[0x82, 0x02, 0x99, 0x00, 0x04]).is_none());
    }

    #[test]
    fn extract_body_truncated_inner_is_none() {
        // inner array(info=24) without follow-on length byte.
        assert!(extract_block_body_cbor(&[0x82, 0x02, 0x98]).is_none());
    }

    #[test]
    fn extract_body_synthetic_shelley_returns_concat() {
        // Outer array(2): [era_tag=2, [header=uint(7), tx_bodies=array(0),
        // witnesses=array(0), aux_data=map(0)]].
        // Body components are the last 3 elements: 0x80, 0x80, 0xa0 → 3 bytes total.
        let cbor = [0x82, 0x02, 0x84, 0x07, 0x80, 0x80, 0xa0];
        let body = extract_block_body_cbor(&cbor).unwrap();
        assert_eq!(body, &[0x80, 0x80, 0xa0]);
    }

    // ── extract_block_body_components ────────────────────────────────────────

    #[test]
    fn extract_components_empty_is_none() {
        assert!(extract_block_body_components(&[]).is_none());
    }

    #[test]
    fn extract_components_non_array_is_none() {
        assert!(extract_block_body_components(&[0x00]).is_none());
    }

    #[test]
    fn extract_components_outer_len_not_two_is_none() {
        assert!(extract_block_body_components(&[0x83, 0x00, 0x00, 0x00]).is_none());
    }

    #[test]
    fn extract_components_outer_info_unsupported() {
        assert!(extract_block_body_components(&[0x9b, 0, 0, 0, 0, 0, 0, 0, 2]).is_none());
    }

    #[test]
    fn extract_components_byron_is_none() {
        assert!(extract_block_body_components(&[0x82, 0x00, 0x80]).is_none());
        assert!(extract_block_body_components(&[0x82, 0x01, 0x80]).is_none());
    }

    #[test]
    fn extract_components_era_tag_wrong_major_is_none() {
        assert!(extract_block_body_components(&[0x82, 0x40]).is_none());
    }

    #[test]
    fn extract_components_era_tag_info_unsupported() {
        assert!(extract_block_body_components(&[0x82, 0x19, 0x00, 0x05]).is_none());
    }

    #[test]
    fn extract_components_inner_not_array_is_none() {
        assert!(extract_block_body_components(&[0x82, 0x02, 0x00]).is_none());
    }

    #[test]
    fn extract_components_inner_too_short_is_none() {
        assert!(extract_block_body_components(&[0x82, 0x02, 0x83, 0x00, 0x00, 0x00]).is_none());
    }

    #[test]
    fn extract_components_inner_info_unsupported() {
        assert!(extract_block_body_components(&[0x82, 0x02, 0x99, 0x00, 0x04]).is_none());
    }

    #[test]
    fn extract_components_truncated_inner_is_none() {
        assert!(extract_block_body_components(&[0x82, 0x02, 0x98]).is_none());
    }

    #[test]
    fn extract_components_shelley_three_components() {
        // Shelley/Allegra/Mary: array(4) = header + 3 body components.
        let cbor = [0x82, 0x02, 0x84, 0x07, 0x80, 0x80, 0xa0];
        let comps = extract_block_body_components(&cbor).unwrap();
        assert_eq!(comps.len(), 3);
        assert_eq!(comps[0], &[0x80]);
        assert_eq!(comps[1], &[0x80]);
        assert_eq!(comps[2], &[0xa0]);
    }

    #[test]
    fn extract_components_alonzo_four_components() {
        // Alonzo+: array(5) = header + 4 body components.
        let cbor = [0x82, 0x05, 0x85, 0x07, 0x80, 0x80, 0xa0, 0x80];
        let comps = extract_block_body_components(&cbor).unwrap();
        assert_eq!(comps.len(), 4);
        assert_eq!(comps[0], &[0x80]);
        assert_eq!(comps[3], &[0x80]);
    }

    #[test]
    fn extract_components_truncated_component_is_none() {
        // inner array(4) but the second component is truncated (0x98 needs a follow-on).
        let cbor = [0x82, 0x02, 0x84, 0x07, 0x80, 0x98];
        assert!(extract_block_body_components(&cbor).is_none());
    }
}
