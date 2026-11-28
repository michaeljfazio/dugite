//! Iterative decoder driver for recursive CBOR grammars (metadata, Plutus `Data`).
//!
//! Haskell decodes both with plain recursion and no depth limit
//! (`decodeMetadatum`, `Cardano.Ledger.Metadata` `Metadata.hs:153`; plutus-core
//! `PlutusCore.Data.decodeData`): the only bound on a transaction is its size, so a
//! valid transaction carries about 16,000 levels of nesting. GHC's stack grows on
//! the heap. A recursive Rust decoder either overflows the native stack or needs a
//! depth cap, and a depth cap rejects chain data the reference node accepts
//! (preview block 4,821,137 halted every dugite node that way).
//!
//! [`read_tree`] keeps the open containers on an explicit stack instead, so the
//! native stack use is constant and the memory use is bounded by the input length.
//! The caller supplies only the *local* grammar: how to read one value head
//! ([`Open`]) and how to assemble a finished container ([`read_tree`]'s `finish`).

use crate::decode::reader::Reader;
use crate::error::SerializationError;
use minicbor::data::Type;

/// Initial `Vec` capacity for an open container, independent of its declared length.
const INITIAL_CAPACITY_HINT: u64 = 4;

/// One open container.
pub(crate) struct Frame<T, K> {
    /// Caller-defined container kind, handed back to `finish`.
    pub kind: K,
    /// A map: `items` holds alternating keys and values and `finish` pairs them.
    pub is_map: bool,
    /// Items still to read (map keys and values counted separately). `None` for an
    /// indefinite-length container, which ends at a break.
    pub remaining: Option<u64>,
    /// Consume one more break once the container is complete: the outer record of
    /// an indefinite-length `Constr` alternative encoded as `tag(102) [alt, [..]]`.
    pub close_break: bool,
    /// Items read so far.
    pub items: Vec<T>,
}

impl<T, K> Frame<T, K> {
    /// A frame for a container whose header has just been read. `declared` is the
    /// element count of a definite container or `None` for an indefinite one.
    pub fn new(kind: K, is_map: bool, declared: Option<u64>, close_break: bool) -> Self {
        let width = if is_map { 2 } else { 1 };
        let remaining = declared.map(|n| n.saturating_mul(width));
        // A small FIXED hint, never derived from the declared length. Each open
        // level holds its own `Vec`, so a hint of "up to the bytes left in the input"
        // (what a flat decoder may use) multiplies by the nesting depth: 16,000
        // levels that each declare 2^32 - 1 items would reserve 16,000 times the
        // remaining input. With a constant hint the live allocation is linear in the
        // items actually read, i.e. in the input length.
        let capacity = remaining.map_or(0, |n| n.min(INITIAL_CAPACITY_HINT) as usize);
        Frame {
            kind,
            is_map,
            remaining,
            close_break,
            items: Vec::with_capacity(capacity),
        }
    }
}

/// What reading one value head produced.
pub(crate) enum Open<T, K> {
    /// A complete scalar.
    Leaf(T),
    /// A container header was consumed; its items follow.
    Branch(Frame<T, K>),
}

/// Read one value, recursively, with an explicit stack.
///
/// `open` consumes one value head; for a container it returns a [`Frame`] and the
/// driver reads the items. `finish` builds the value from a completed container; a
/// map's items arrive flat (`k0, v0, k1, v1, ..`), regroup them with [`into_pairs`].
pub(crate) fn read_tree<'b, T, K>(
    r: &mut Reader<'b>,
    mut open: impl FnMut(&mut Reader<'b>) -> Result<Open<T, K>, SerializationError>,
    mut finish: impl FnMut(K, Vec<T>) -> T,
) -> Result<T, SerializationError> {
    let mut stack: Vec<Frame<T, K>> = Vec::new();
    // A finished value waiting to be delivered to its parent.
    let mut done: Option<T> = None;
    loop {
        if let Some(value) = done.take() {
            match stack.last_mut() {
                None => return Ok(value),
                Some(parent) => {
                    parent.items.push(value);
                    if let Some(n) = parent.remaining.as_mut() {
                        *n -= 1;
                    }
                }
            }
        }
        // Complete the innermost container if it has all its items.
        if let Some(top) = stack.last_mut() {
            let complete = match top.remaining {
                Some(n) => n == 0,
                // An indefinite container ends at a break. In a map the break is
                // only legal where a key would start.
                None => {
                    let at_key = !top.is_map || top.items.len() % 2 == 0;
                    if at_key && r.peek_major()? == Type::Break {
                        r.expect_break()?;
                        true
                    } else {
                        false
                    }
                }
            };
            if complete {
                let frame = stack.pop().expect("a frame was just inspected");
                if frame.close_break {
                    r.expect_break()?;
                }
                done = Some(finish(frame.kind, frame.items));
                continue;
            }
        }
        match open(r)? {
            Open::Leaf(value) => done = Some(value),
            Open::Branch(frame) => stack.push(frame),
        }
    }
}

/// Group a flat `[k0, v0, k1, v1, ..]` vector into key/value pairs.
pub(crate) fn into_pairs<T>(flat: Vec<T>) -> Vec<(T, T)> {
    let mut out = Vec::with_capacity(flat.len() / 2);
    let mut it = flat.into_iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        out.push((k, v));
    }
    out
}
