//! An independent, byte-level model of cardano-ledger's per-era `TxAuxData` decoders, and a
//! differential test of [`decode_alonzo_auxiliary_data`] against it (#1169).
//!
//! The model shares no code with the decoder: it has its own CBOR token reader (no `minicbor`,
//! no [`Reader`]), and it is written from the Haskell source rather than from the Rust. Every
//! grammar rule cites the Haskell it reproduces
//! (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5):
//!
//! - `Shelley/TxAuxData.hs:63-68`: Shelley aux data is `Map Word64 Metadatum`, nothing else.
//! - `Allegra/TxAuxData.hs:185-210`: `peekTokenType`; any map token is the bare form, any list
//!   token is `RecD`, anything else fails. Mary reuses the Allegra type (`Mary/TxAuxData.hs:28`).
//! - `Alonzo/TxAuxData.hs:210-313`: map, list or `TypeTag` (`decodeTxAuxDataByTokenType`);
//!   Babbage, Conway and Dijkstra reuse `AlonzoTxAuxData` (`:24` of their `TxAuxData.hs`).
//! - `Coders.hs:482`: `decodeCount (RecD cn) n = decodeRecordNamed "RecD" (const n) (pure ..)`;
//!   `Decoder.hs:700-720`: `decodeRecordNamed` -> `decodeListLikeT`.
//! - `Decoder.hs:1229-1288`: `decodeSparseKeyed`; `Coders.hs:530-560`: `decodeSparse`.
//! - `Decoder.hs:810-832`: `Map` decoding, duplicates rejected from version 9.
//! - `Metadata.hs:decodeMetadatum`, `Scripts.hs` of Shelley/Allegra/Dijkstra, `Credential.hs`.
//!
//! Two leaf behaviours are deliberately NOT the upstream ones, because this change leaves them
//! as they were: Haskell accepts an indefinite byte string for a key hash and for a metadatum
//! chunk from decoder version 12 (`decodeByteArray`, `decodeBytes`), and dugite reads both
//! definite-only (tracked in #1260). The model pins the definite-only
//! reading at every version, so a disagreement it reports is about the aux-data grammar.
//!
//! The 64-byte metadatum leaf bound (`Metadata.hs`, enforced above decoder version 2) is
//! enforced by dugite's Phase-1 rule rather than at decode time; the model reports it as
//! [`Why::Oversize`] so the harness can keep it apart from a real disagreement.

// The model is test-only. It lives in an inner `cfg(test)` module so the byte-field audit of
// the production sources (`tests/conformance` scrub) does not see its cursor.
#[cfg(test)]
mod model {
    use crate::decode::era_alonzo::decode_alonzo_auxiliary_data;
    use crate::decode::reader::Reader;
    use dugite_primitives::era::Era;

    /// Why the model refused an input.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Why {
        /// A grammar violation.
        Bad,
        /// A metadatum `bytes`/`text` leaf over 64 bytes (decoder version > 2). Upstream rejects at
        /// decode time; dugite rejects the same transaction in Phase-1.
        Oversize,
    }

    type M<T> = Result<T, Why>;

    /// The decoder version (`eraProtVerLow`) of each era.
    fn dv(era: Era) -> u32 {
        match era {
            Era::Byron | Era::Shelley => 2,
            Era::Allegra => 3,
            Era::Mary => 4,
            Era::Alonzo => 5,
            Era::Babbage => 7,
            Era::Conway => 9,
            Era::Dijkstra => 12,
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Arg {
        Val(u64),
        Indef,
    }

    struct Cur<'a> {
        b: &'a [u8],
        p: usize,
    }

    impl<'a> Cur<'a> {
        fn byte(&self) -> M<u8> {
            self.b.get(self.p).copied().ok_or(Why::Bad)
        }

        fn major(&self) -> M<u8> {
            Ok(self.byte()? >> 5)
        }

        fn is_break(&self) -> bool {
            self.b.get(self.p) == Some(&0xff)
        }

        /// Consume an initial byte and its argument. Returns the major type and the argument.
        fn head(&mut self) -> M<(u8, Arg)> {
            let ib = self.byte()?;
            self.p += 1;
            let major = ib >> 5;
            let info = ib & 0x1f;
            let width = match info {
                0..=23 => return Ok((major, Arg::Val(u64::from(info)))),
                24 => 1usize,
                25 => 2,
                26 => 4,
                27 => 8,
                31 if matches!(major, 2..=5) => return Ok((major, Arg::Indef)),
                _ => return Err(Why::Bad),
            };
            let end = self.p.checked_add(width).ok_or(Why::Bad)?;
            let raw = self.b.get(self.p..end).ok_or(Why::Bad)?;
            let mut v = 0u64;
            for x in raw {
                v = (v << 8) | u64::from(*x);
            }
            self.p = end;
            Ok((major, Arg::Val(v)))
        }

        fn payload(&mut self, n: u64) -> M<&'a [u8]> {
            let n = usize::try_from(n).map_err(|_| Why::Bad)?;
            let end = self.p.checked_add(n).ok_or(Why::Bad)?;
            let s = self.b.get(self.p..end).ok_or(Why::Bad)?;
            self.p = end;
            Ok(s)
        }

        fn eat_break(&mut self) -> M<()> {
            if self.is_break() {
                self.p += 1;
                Ok(())
            } else {
                Err(Why::Bad)
            }
        }

        /// `decodeWord`: an unsigned integer of any width.
        fn word(&mut self) -> M<u64> {
            match self.head()? {
                (0, Arg::Val(v)) => Ok(v),
                _ => Err(Why::Bad),
            }
        }

        /// `decodeInt`: a machine `Int`.
        fn int(&mut self) -> M<i64> {
            match self.head()? {
                (0, Arg::Val(v)) => i64::try_from(v).map_err(|_| Why::Bad),
                (1, Arg::Val(v)) => i64::try_from(v).map(|x| -1 - x).map_err(|_| Why::Bad),
                _ => Err(Why::Bad),
            }
        }

        /// A definite byte string of exactly `want` bytes (`Hash` decoding).
        fn hash(&mut self, want: u64) -> M<()> {
            match self.head()? {
                (2, Arg::Val(n)) if n == want => self.payload(n).map(|_| ()),
                _ => Err(Why::Bad),
            }
        }

        /// `[* a]`, definite or indefinite.
        fn list(&mut self, mut item: impl FnMut(&mut Self) -> M<()>) -> M<()> {
            match self.head()? {
                (4, Arg::Val(n)) => {
                    for _ in 0..n {
                        item(self)?;
                    }
                    Ok(())
                }
                (4, Arg::Indef) => {
                    while !self.is_break() {
                        item(self)?;
                    }
                    self.eat_break()
                }
                _ => Err(Why::Bad),
            }
        }
    }

    /// `decodeMetadatum` (`Metadata.hs`).
    fn metadatum(c: &mut Cur, check_sizes: bool) -> M<()> {
        match c.major()? {
            0 | 1 => c.head().map(|_| ()),
            2 | 3 => {
                let text = c.major()? == 3;
                let (_, arg) = c.head()?;
                let total = match arg {
                    Arg::Val(n) => {
                        let s = c.payload(n)?;
                        if text && std::str::from_utf8(s).is_err() {
                            return Err(Why::Bad);
                        }
                        n
                    }
                    Arg::Indef => {
                        let mut total = 0u64;
                        while !c.is_break() {
                            match c.head()? {
                                (m, Arg::Val(n)) if (m == 3) == text && (m == 2 || m == 3) => {
                                    let s = c.payload(n)?;
                                    total += n;
                                    // Each text chunk is validated on its own (`decodeString`).
                                    if text && std::str::from_utf8(s).is_err() {
                                        return Err(Why::Bad);
                                    }
                                }
                                _ => return Err(Why::Bad),
                            }
                        }
                        c.eat_break()?;
                        total
                    }
                };
                if check_sizes && total > 64 {
                    return Err(Why::Oversize);
                }
                Ok(())
            }
            4 => {
                let (_, arg) = c.head()?;
                match arg {
                    Arg::Val(n) => {
                        for _ in 0..n {
                            metadatum(c, check_sizes)?;
                        }
                    }
                    Arg::Indef => {
                        while !c.is_break() {
                            metadatum(c, check_sizes)?;
                        }
                        c.eat_break()?;
                    }
                }
                Ok(())
            }
            5 => {
                let (_, arg) = c.head()?;
                match arg {
                    Arg::Val(n) => {
                        for _ in 0..n {
                            metadatum(c, check_sizes)?;
                            metadatum(c, check_sizes)?;
                        }
                    }
                    Arg::Indef => {
                        while !c.is_break() {
                            metadatum(c, check_sizes)?;
                            metadatum(c, check_sizes)?;
                        }
                        c.eat_break()?;
                    }
                }
                Ok(())
            }
            _ => Err(Why::Bad),
        }
    }

    /// `Map Word64 Metadatum` (`decCBOR`): duplicates are a failure from version 9.
    fn metadata_map(c: &mut Cur, v: u32) -> M<()> {
        let mut seen = std::collections::BTreeSet::new();
        let mut entry = |c: &mut Cur| -> M<()> {
            let k = c.word()?;
            metadatum(c, v > 2)?;
            if !seen.insert(k) && v >= 9 {
                return Err(Why::Bad);
            }
            Ok(())
        };
        match c.head()? {
            (5, Arg::Val(n)) => {
                for _ in 0..n {
                    entry(c)?;
                }
                Ok(())
            }
            (5, Arg::Indef) => {
                while !c.is_break() {
                    entry(c)?;
                }
                c.eat_break()
            }
            _ => Err(Why::Bad),
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Dial {
        Shelley,
        Timelock,
        Dijkstra,
    }

    fn dial(era: Era) -> Dial {
        match era {
            Era::Byron | Era::Shelley => Dial::Shelley,
            Era::Dijkstra => Dial::Dijkstra,
            _ => Dial::Timelock,
        }
    }

    /// One native script: `decodeRecordSum` over the dialect's constructors.
    fn script(c: &mut Cur, d: Dial) -> M<()> {
        let (m, arg) = c.head()?;
        if m != 4 {
            return Err(Why::Bad);
        }
        let tag = c.word()?;
        let size = match tag {
            0 => {
                c.hash(28)?;
                2
            }
            1 | 2 => {
                c.list(|c| script(c, d))?;
                2
            }
            3 => {
                c.int()?;
                c.list(|c| script(c, d))?;
                3
            }
            4 | 5 if d != Dial::Shelley => {
                c.word()?;
                2
            }
            6 if d == Dial::Dijkstra => {
                // `Credential`, decoder version >= 12: `decodeRecordSum "Credential"`.
                let (m, a) = c.head()?;
                if m != 4 {
                    return Err(Why::Bad);
                }
                match c.word()? {
                    0 | 1 => c.hash(28)?,
                    _ => return Err(Why::Bad),
                }
                match a {
                    Arg::Val(2) => {}
                    Arg::Indef => c.eat_break()?,
                    _ => return Err(Why::Bad),
                }
                2
            }
            _ => return Err(Why::Bad),
        };
        match arg {
            Arg::Val(n) if n == size => Ok(()),
            Arg::Indef => c.eat_break(),
            _ => Err(Why::Bad),
        }
    }

    /// `[PlutusBinary]`: definite byte strings (indefinite from version 12).
    fn plutus_list(c: &mut Cur, v: u32) -> M<()> {
        c.list(|c| match c.head()? {
            (2, Arg::Val(n)) => c.payload(n).map(|_| ()),
            (2, Arg::Indef) if v >= 12 => {
                while !c.is_break() {
                    match c.head()? {
                        (2, Arg::Val(n)) => {
                            c.payload(n)?;
                        }
                        _ => return Err(Why::Bad),
                    }
                }
                c.eat_break()
            }
            _ => Err(Why::Bad),
        })
    }

    /// The accepted prefix length of `bytes` as `era`'s auxiliary data, or why it is refused.
    pub(crate) fn model_aux(era: Era, bytes: &[u8]) -> M<usize> {
        let v = dv(era);
        let d = dial(era);
        let mut c = Cur { b: bytes, p: 0 };
        let shelley = d == Dial::Shelley;
        let has_tag = v >= 5;
        match c.major()? {
            5 => metadata_map(&mut c, v)?,
            4 if !shelley => {
                // `RecD` below 12: the size check, or the break, comes BEFORE the fields.
                // From 12 `decodeRecordNamed` wraps the field reads and checks after them.
                let (_, arg) = c.head()?;
                let close = |c: &mut Cur, arg: Arg| match arg {
                    Arg::Val(2) => Ok(()),
                    Arg::Indef => c.eat_break(),
                    _ => Err(Why::Bad),
                };
                if v >= 12 {
                    metadata_map(&mut c, v)?;
                    c.list(|c| script(c, d))?;
                    close(&mut c, arg)?;
                } else {
                    close(&mut c, arg)?;
                    metadata_map(&mut c, v)?;
                    c.list(|c| script(c, d))?;
                }
            }
            6 if has_tag => {
                match c.head()? {
                    (6, Arg::Val(259)) => {}
                    _ => return Err(Why::Bad),
                }
                let mut seen = std::collections::BTreeSet::new();
                let mut entry = |c: &mut Cur| -> M<()> {
                    let k = c.word()?;
                    if !seen.insert(k) {
                        return Err(Why::Bad);
                    }
                    match k {
                        0 => metadata_map(c, v),
                        1 => c.list(|c| script(c, d)),
                        2 if v >= 5 => plutus_list(c, v),
                        3 if v >= 7 => plutus_list(c, v),
                        4 if v >= 9 => plutus_list(c, v),
                        5 if v >= 12 => plutus_list(c, v),
                        _ => Err(Why::Bad),
                    }
                };
                match c.head()? {
                    (5, Arg::Val(n)) => {
                        for _ in 0..n {
                            entry(&mut c)?;
                        }
                    }
                    (5, Arg::Indef) => {
                        while !c.is_break() {
                            entry(&mut c)?;
                        }
                        c.eat_break()?;
                    }
                    _ => return Err(Why::Bad),
                }
            }
            _ => return Err(Why::Bad),
        }
        Ok(c.p)
    }

    // ---------------------------------------------------------------------------
    // Corpus generator
    // ---------------------------------------------------------------------------

    struct G(u64);

    impl G {
        fn next(&mut self) -> u64 {
            // xorshift64*
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
        fn pct(&mut self, p: u64) -> bool {
            self.below(100) < p
        }
        fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
            xs[self.below(xs.len() as u64) as usize]
        }

        /// A CBOR head, usually minimal, sometimes in a wider-than-necessary encoding.
        fn head(&mut self, major: u8, v: u64) -> Vec<u8> {
            let m = major << 5;
            let min = if v < 24 {
                0
            } else if v <= 0xff {
                1
            } else if v <= 0xffff {
                2
            } else if v <= 0xffff_ffff {
                3
            } else {
                4
            };
            let w = if self.pct(85) {
                min
            } else {
                min + self.below(5 - min as u64) as usize
            };
            let mut out = Vec::new();
            match w {
                0 => out.push(m | v as u8),
                1 => {
                    out.push(m | 24);
                    out.push(v as u8);
                }
                2 => {
                    out.push(m | 25);
                    out.extend_from_slice(&(v as u16).to_be_bytes());
                }
                3 => {
                    out.push(m | 26);
                    out.extend_from_slice(&(v as u32).to_be_bytes());
                }
                _ => {
                    out.push(m | 27);
                    out.extend_from_slice(&v.to_be_bytes());
                }
            }
            out
        }

        fn uint_value(&mut self) -> u64 {
            match self.below(8) {
                0..=3 => self.below(30),
                4 => self.pick(&[23, 24, 255, 256, 65535, 65536]),
                5 => self.pick(&[0xffff_ffff, 0x1_0000_0000, 259, 258]),
                6 => self.pick(&[u64::MAX, i64::MAX as u64, i64::MAX as u64 + 1]),
                _ => self.next(),
            }
        }

        fn uint(&mut self) -> Vec<u8> {
            let v = self.uint_value();
            self.head(0, v)
        }

        fn bytes_item(&mut self, n: usize, indef: bool) -> Vec<u8> {
            let body: Vec<u8> = (0..n).map(|_| self.next() as u8).collect();
            if !indef {
                let mut out = self.head(2, n as u64);
                out.extend(body);
                return out;
            }
            let mut out = vec![0x5f];
            let mut rest = &body[..];
            while !rest.is_empty() {
                let k = 1 + self.below(rest.len() as u64) as usize;
                out.extend(self.head(2, k as u64));
                out.extend_from_slice(&rest[..k]);
                rest = &rest[k..];
            }
            out.push(0xff);
            out
        }

        fn text_item(&mut self, n: usize, indef: bool) -> Vec<u8> {
            let mut body: Vec<u8> = (0..n).map(|_| b'a' + self.below(26) as u8).collect();
            if n >= 2 && self.pct(10) {
                // Multi-byte or invalid UTF-8.
                let i = self.below(n as u64 - 1) as usize;
                if self.pct(50) {
                    body[i] = 0xc3;
                    body[i + 1] = 0xa9;
                } else {
                    body[i] = 0xff;
                }
            }
            if !indef {
                let mut out = self.head(3, n as u64);
                out.extend(body);
                return out;
            }
            let mut out = vec![0x7f];
            let mut rest = &body[..];
            while !rest.is_empty() {
                let k = 1 + self.below(rest.len() as u64) as usize;
                out.extend(self.head(3, k as u64));
                out.extend_from_slice(&rest[..k]);
                rest = &rest[k..];
            }
            out.push(0xff);
            out
        }

        fn leaf_len(&mut self) -> usize {
            match self.below(6) {
                0 => 64,
                1 => 65,
                2 => 0,
                _ => self.below(12) as usize,
            }
        }

        fn metadatum(&mut self, depth: u32) -> Vec<u8> {
            let kinds = if depth == 0 { 4 } else { 6 };
            match self.below(kinds) {
                0 => self.uint(),
                1 => {
                    let v = self.uint_value();
                    self.head(1, v)
                }
                2 => {
                    let n = self.leaf_len();
                    let indef = self.pct(15);
                    self.bytes_item(n, indef)
                }
                3 => {
                    let n = self.leaf_len();
                    let indef = self.pct(15);
                    self.text_item(n, indef)
                }
                4 => {
                    let n = self.below(3);
                    let mut out = if self.pct(80) {
                        self.head(4, n)
                    } else {
                        vec![0x9f]
                    };
                    let indef = out == [0x9f];
                    for _ in 0..n {
                        out.extend(self.metadatum(depth - 1));
                    }
                    if indef {
                        out.push(0xff);
                    }
                    out
                }
                _ => {
                    let n = self.below(3);
                    let mut out = if self.pct(80) {
                        self.head(5, n)
                    } else {
                        vec![0xbf]
                    };
                    let indef = out == [0xbf];
                    for _ in 0..n {
                        out.extend(self.metadatum(depth - 1));
                        out.extend(self.metadatum(depth - 1));
                    }
                    if indef {
                        out.push(0xff);
                    }
                    out
                }
            }
        }

        fn metadata_map(&mut self) -> Vec<u8> {
            let n = self.below(4);
            let indef = self.pct(25);
            let mut out = if indef { vec![0xbf] } else { self.head(5, n) };
            let mut last = 0;
            for _ in 0..n {
                // Repeated labels exercise the version-9 duplicate rule.
                let label = if self.pct(25) { last } else { self.below(300) };
                last = label;
                out.extend(self.head(0, label));
                out.extend(self.metadatum(2));
            }
            if indef {
                out.push(0xff);
            }
            out
        }

        /// A record: `tag` and `body` items under an array header, which usually declares the
        /// right size and sometimes does not.
        fn record(&mut self, tag: u64, body: Vec<Vec<u8>>) -> Vec<u8> {
            let size = 1 + body.len() as u64;
            let mut out = if self.pct(18) {
                vec![0x9f]
            } else if self.pct(8) {
                let off = self.pick(&[size + 1, size.saturating_sub(1), 0, 5]);
                self.head(4, off)
            } else {
                self.head(4, size)
            };
            let indef = out == [0x9f];
            out.extend(self.head(0, tag));
            for b in body {
                out.extend(b);
            }
            if indef {
                out.push(0xff);
            }
            out
        }

        fn hash28(&mut self) -> Vec<u8> {
            let n = if self.pct(92) {
                28
            } else {
                self.pick(&[27, 29, 0, 32])
            };
            self.bytes_item(n, false)
        }

        fn script(&mut self, depth: u32) -> Vec<u8> {
            let tag = if depth == 0 {
                self.pick(&[0, 4, 5, 6, 7])
            } else {
                match self.below(12) {
                    0..=6 => self.below(6),
                    7 => 6,
                    8 => 7,
                    9 => self.uint_value() % 10,
                    _ => self.below(4),
                }
            };
            match tag {
                0 => {
                    let h = self.hash28();
                    self.record(0, vec![h])
                }
                1 | 2 => {
                    let l = self.script_list(depth.saturating_sub(1));
                    self.record(tag, vec![l])
                }
                3 => {
                    let m = match self.below(6) {
                        0 => self.head(1, 0),
                        1 => {
                            let v = i64::MAX as u64;
                            self.head(0, v)
                        }
                        2 => {
                            let v = i64::MAX as u64 + 1;
                            self.head(0, v)
                        }
                        3 => {
                            let v = i64::MAX as u64 + 1;
                            self.head(1, v)
                        }
                        4 => {
                            let v = i64::MAX as u64;
                            self.head(1, v)
                        }
                        _ => {
                            let v = self.below(4);
                            self.head(0, v)
                        }
                    };
                    let l = self.script_list(depth.saturating_sub(1));
                    self.record(3, vec![m, l])
                }
                4 | 5 => {
                    let s = self.uint();
                    self.record(tag, vec![s])
                }
                6 => {
                    let cred_tag = self.below(3);
                    let h = self.hash28();
                    let cred = self.record(cred_tag, vec![h]);
                    // `record` prefixed a tag already; a credential is `[0|1, hash]`.
                    self.record(6, vec![cred])
                }
                _ => {
                    let s = self.uint();
                    self.record(tag, vec![s])
                }
            }
        }

        fn script_list(&mut self, depth: u32) -> Vec<u8> {
            let n = self.below(3);
            let indef = self.pct(25);
            let mut out = if indef { vec![0x9f] } else { self.head(4, n) };
            for _ in 0..n {
                out.extend(self.script(depth));
            }
            if indef {
                out.push(0xff);
            }
            out
        }

        fn plutus_list(&mut self) -> Vec<u8> {
            let n = self.below(3);
            let indef = self.pct(20);
            let mut out = if indef { vec![0x9f] } else { self.head(4, n) };
            for _ in 0..n {
                if self.pct(4) {
                    out.extend(self.uint());
                } else {
                    let len = self.below(20) as usize;
                    let chunked = self.pct(8);
                    out.extend(self.bytes_item(len, chunked));
                }
            }
            if indef {
                out.push(0xff);
            }
            out
        }

        fn junk_item(&mut self) -> Vec<u8> {
            match self.below(6) {
                0 => vec![0xf6],
                1 => vec![0xf5],
                2 => self.uint(),
                3 => self.bytes_item(3, false),
                4 => self.text_item(3, false),
                _ => vec![0x80],
            }
        }

        fn tag259_map(&mut self) -> Vec<u8> {
            let n = self.below(5);
            let indef = self.pct(25);
            let mut out = if indef { vec![0xbf] } else { self.head(5, n) };
            let mut last = 0;
            for _ in 0..n {
                let k = if self.pct(12) {
                    last
                } else {
                    match self.below(10) {
                        0..=7 => self.below(6),
                        8 => self.below(9),
                        _ => self.uint_value(),
                    }
                };
                last = k;
                if self.pct(2) {
                    // A key that is not an unsigned integer.
                    out.extend(self.junk_item());
                } else {
                    out.extend(self.head(0, k));
                }
                let value = if self.pct(7) {
                    self.junk_item()
                } else {
                    match k {
                        0 => self.metadata_map(),
                        1 => self.script_list(2),
                        _ => self.plutus_list(),
                    }
                };
                out.extend(value);
            }
            if indef {
                out.push(0xff);
            }
            out
        }

        fn aux(&mut self) -> Vec<u8> {
            let mut out = match self.below(100) {
                0..=27 => self.metadata_map(),
                28..=55 => {
                    // `[metadata, scripts]` and its malformed relatives.
                    let r = self.below(100);
                    let (m, s) = (self.metadata_map(), self.script_list(2));
                    match r {
                        0..=64 => {
                            let mut v = self.head(4, 2);
                            v.extend(m);
                            v.extend(s);
                            v
                        }
                        65..=79 => {
                            let mut v = vec![0x9f];
                            v.extend(m);
                            v.extend(s);
                            v.push(0xff);
                            v
                        }
                        80..=85 => {
                            // `9f ff <map> <list>`: the `RecD` break-first reading.
                            let mut v = vec![0x9f, 0xff];
                            v.extend(m);
                            v.extend(s);
                            v
                        }
                        86..=92 => {
                            let n = self.pick(&[0, 1, 3, 4]);
                            let mut v = self.head(4, n);
                            v.extend(m);
                            v.extend(s);
                            if n == 3 {
                                v.extend(self.junk_item());
                            }
                            v
                        }
                        _ => {
                            let mut v = self.head(4, 2);
                            v.extend(s);
                            v.extend(m);
                            v
                        }
                    }
                }
                56..=85 => {
                    let tag = match self.below(10) {
                        0..=7 => 259,
                        8 => self.pick(&[258, 260, 24, 0]),
                        _ => self.uint_value(),
                    };
                    let mut v = self.head(6, tag);
                    if self.pct(95) {
                        v.extend(self.tag259_map());
                    } else {
                        v.extend(self.junk_item());
                    }
                    v
                }
                86..=92 => self.junk_item(),
                _ => {
                    let n = 1 + self.below(8) as usize;
                    (0..n)
                        .map(|_| {
                            self.pick(&[
                                0x80u8, 0xa0, 0x9f, 0xbf, 0xff, 0xd9, 0x01, 0x03, 0x82, 0x83, 0x00,
                                0x01, 0x58, 0x1c,
                            ])
                        })
                        .collect()
                }
            };
            if self.pct(15) && !out.is_empty() {
                // Byte-level damage.
                let i = self.below(out.len() as u64) as usize;
                match self.below(4) {
                    0 => out[i] ^= 1 << self.below(8),
                    1 => {
                        out.remove(i);
                    }
                    2 => out.insert(i, self.next() as u8),
                    _ => out.truncate(i),
                }
            }
            if self.pct(10) {
                let n = 1 + self.below(3);
                for _ in 0..n {
                    out.push(self.next() as u8);
                }
            }
            out
        }
    }

    const ERAS: [Era; 7] = [
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
        Era::Conway,
        Era::Dijkstra,
    ];

    #[derive(Default, Debug)]
    struct Tally {
        cases: u64,
        both_accept: u64,
        both_reject: u64,
        /// Model accepts, decoder rejects: a replay hazard. Must be 0.
        model_accepts_branch_rejects: u64,
        /// Model rejects (grammar), decoder accepts: an accept-where-Haskell-rejects. Must be 0.
        model_rejects_branch_accepts: u64,
        /// Model rejects an over-64-byte metadatum leaf, decoder accepts (Phase-1 rejects later).
        oversize_deferred_to_phase1: u64,
        /// Both accept but consumed different byte counts. Must be 0.
        consumed_differs: u64,
    }

    /// A disagreement fails the test, unless `AUX_DIFF_TALLY_ONLY` is set: then it is only counted
    /// (used to measure how far an older decoder is from the model).
    fn disagree(msg: String) {
        if std::env::var_os("AUX_DIFF_TALLY_ONLY").is_none() {
            panic!("{msg}");
        }
    }

    fn run_corpus(cases: u64, seed: u64) -> [(Era, Tally); 7] {
        let mut g = G(seed | 1);
        let mut tallies: [(Era, Tally); 7] = ERAS.map(|e| (e, Tally::default()));
        for n in 0..cases {
            let bytes = g.aux();
            for (era, t) in tallies.iter_mut() {
                t.cases += 1;
                let model = model_aux(*era, &bytes);
                // The era's own decoder version: the leaf-size check is `version > 2`.
                let mut r = Reader::for_era(&bytes, *era);
                let branch = decode_alonzo_auxiliary_data(&mut r, *era).map(|_| r.position());
                match (model, branch) {
                    (Ok(a), Ok(b)) => {
                        t.both_accept += 1;
                        if a != b {
                            t.consumed_differs += 1;
                            disagree(format!(
                                "{era:?} case {n}: consumed {a} vs {b}: {}",
                                hex::encode(&bytes)
                            ));
                        }
                    }
                    (Err(_), Err(_)) => t.both_reject += 1,
                    (Ok(_), Err(e)) => {
                        t.model_accepts_branch_rejects += 1;
                        disagree(format!(
                            "{era:?} case {n}: model accepts, decoder rejects ({e}): {}",
                            hex::encode(&bytes)
                        ));
                    }
                    (Err(Why::Oversize), Ok(_)) => t.oversize_deferred_to_phase1 += 1,
                    (Err(Why::Bad), Ok(_)) => {
                        t.model_rejects_branch_accepts += 1;
                        disagree(format!(
                            "{era:?} case {n}: model rejects, decoder accepts: {}",
                            hex::encode(&bytes)
                        ));
                    }
                }
            }
        }
        tallies
    }

    #[test]
    fn aux_data_decoder_matches_the_haskell_grammar_model() {
        let cases = std::env::var("AUX_DIFF_CASES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(30_000u64);
        let seed = std::env::var("AUX_DIFF_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0x1169_0000_0000_0001u64);
        let tallies = run_corpus(cases, seed);
        let mut total = Tally::default();
        for (era, t) in &tallies {
            eprintln!("{era:?}: {t:?}");
            assert!(
                t.both_accept > 0 && t.both_reject > 0,
                "{era:?}: degenerate corpus"
            );
            total.cases += t.cases;
            total.both_accept += t.both_accept;
            total.both_reject += t.both_reject;
            total.oversize_deferred_to_phase1 += t.oversize_deferred_to_phase1;
            total.model_accepts_branch_rejects += t.model_accepts_branch_rejects;
            total.model_rejects_branch_accepts += t.model_rejects_branch_accepts;
            total.consumed_differs += t.consumed_differs;
        }
        eprintln!("TOTAL: {total:?}");
    }

    /// The model itself, on the shapes the issue names.
    #[test]
    fn model_matches_the_issue_examples() {
        // A Conway aux script `[5, 2000, 0]` fails matchSize in every outer shape.
        let script = "830519".to_owned() + "07d000";
        for outer in [
            format!("9fa081{script}ff"),
            format!("83a081{script}"),
            format!("82a081{script}"),
            format!("d90103a101 81{script}").replace(' ', ""),
        ] {
            let bytes = hex::decode(&outer).unwrap();
            for era in ERAS {
                assert!(model_aux(era, &bytes).is_err(), "{era:?} {outer}");
            }
        }
        // The same shapes with a correctly sized script.
        let good = "820519".to_owned() + "07d0";
        let array = hex::decode(format!("82a081{good}")).unwrap();
        let tagged = hex::decode(format!("d90103a10181{good}")).unwrap();
        for era in ERAS {
            assert_eq!(
                model_aux(era, &array).is_ok(),
                era != Era::Shelley,
                "{era:?}"
            );
            assert_eq!(
                model_aux(era, &tagged).is_ok(),
                era >= Era::Alonzo,
                "{era:?}"
            );
        }
    }

    /// Real on-chain auxiliary data, one `<Era> <hex>` per line in the file named by
    /// `AUX_SAMPLES`, by default the committed `tests/fixtures/mainnet_aux_data_samples.txt`
    /// (collected from the Koios REST API, `block_tx_cbor`, and checked against the
    /// `auxiliary_data_hash` of each transaction body). Every sample is a value some node accepted
    /// into a block, so the decoder must accept it, consume it whole, and keep its bytes.
    /// `#` lines are provenance comments.
    #[test]
    fn real_chain_samples_decode() {
        let path = std::env::var("AUX_SAMPLES").unwrap_or_else(|_| {
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/mainnet_aux_data_samples.txt"
            )
            .to_string()
        });
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let (mut n, mut by_era) = (0u64, std::collections::BTreeMap::<String, u64>::new());
        for line in text
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        {
            let (era_name, hex_str) = line.split_once(' ').expect("era and hex");
            let era = match era_name {
                "Shelley" => Era::Shelley,
                "Allegra" => Era::Allegra,
                "Mary" => Era::Mary,
                "Alonzo" => Era::Alonzo,
                "Babbage" => Era::Babbage,
                "Conway" => Era::Conway,
                other => panic!("era {other}"),
            };
            let bytes = hex::decode(hex_str).unwrap();
            let mut r = Reader::for_era(&bytes, era);
            let aux = decode_alonzo_auxiliary_data(&mut r, era)
                .unwrap_or_else(|e| panic!("{era:?} real aux data rejected ({e}): {hex_str}"));
            assert_eq!(r.position(), bytes.len(), "{era:?}: {hex_str}");
            assert_eq!(aux.raw_cbor.as_deref(), Some(&bytes[..]));
            assert_eq!(
                model_aux(era, &bytes).ok(),
                Some(bytes.len()),
                "{era:?}: {hex_str}"
            );
            n += 1;
            *by_era.entry(era_name.to_string()).or_default() += 1;
        }
        eprintln!("REAL SAMPLES decoded: {n} {by_era:?}");
        // The default file must be exercised, not silently empty.
        if std::env::var_os("AUX_SAMPLES").is_none() {
            assert!(n >= 30, "committed samples: only {n} decoded");
            assert_eq!(by_era.len(), 6, "every era is sampled: {by_era:?}");
        }
    }
}
