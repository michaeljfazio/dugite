//! `CBOR.Term` as the handshake of ouroboros-network uses it: version data is read as a
//! term, and a refusal quotes the term with Haskell's `show`.
//!
//! What is a term and how it is shown is cborg 0.2.10.0's `decodeTerm` and
//! `data Term ... deriving Show` (`Codec/CBOR/Term.hs`), with the token types of
//! `decodeTokenTypeTable` (`Codec/CBOR/Read.hs` L1461-1503).

//!
//! The bytes are those of any peer, before it has said who it is. What bounds the work:
//! - A handshake message has at most `MAX_HANDSHAKE_MESSAGE` = 5760 bytes, and one that is
//!   longer is not decoded. A length that a head claims is not believed: nothing is
//!   allocated for it, and a list or map ends with the input.
//! - A message that nests deeper than `codec::MAX_CBOR_DEPTH` = 64 does not get here: the
//!   mux channel does not take it for a message, and the handshake runs into its time limit
//!   of 10 s without an answer. cardano-node has no such limit and would refuse it with the
//!   text. This code does not depend on the limit: each level is a call on a stack that
//!   grows on the heap ([`dugite_primitives::grow`]). No tree of the term is built.
//! - The shown text has at most [`MAX_SHOWN_PER_BYTE`] characters, all ASCII, for each byte
//!   of the term: 75 kB for the longest message.

use dugite_primitives::haskell_show::{haskell_show_double, haskell_show_float, haskell_show_str};
use minicbor::Decoder;
use num_bigint::BigInt;

/// The most that [`show`] writes for a byte: `TTagged 23 (` and `)` for the tag `d7`.
pub(super) const MAX_SHOWN_PER_BYTE: usize = 13;

/// The bytes of the next term. An error is one that `decodeTerm` does not read either.
pub(super) fn next_term<'b>(dec: &mut Decoder<'b>) -> Result<&'b [u8], String> {
    let start = dec.position();
    let rest = &dec.input()[start..];
    let mut walk = Walk {
        input: rest,
        pos: 0,
        out: None,
    };
    walk.term(false)?;
    dec.set_position(start + walk.pos);
    Ok(&rest[..walk.pos])
}

/// `show` of a term that [`next_term`] has read.
pub(super) fn show(term: &[u8]) -> String {
    let mut walk = Walk {
        input: term,
        pos: 0,
        out: Some(String::new()),
    };
    // Read before, so it does not fail.
    let _ = walk.term(false);
    walk.out.unwrap_or_default()
}

/// `show` of a `[Term]`.
pub(super) fn show_list(terms: &[&[u8]]) -> String {
    let shown: Vec<String> = terms.iter().map(|term| show(term)).collect();
    format!("[{}]", shown.join(","))
}

/// The elements of a `TList`: a list of definite length.
pub(super) fn list(term: &[u8]) -> Option<Vec<&[u8]>> {
    let mut dec = Decoder::new(term);
    let len = dec.array().ok()??;
    (0..len).map(|_| next_term(&mut dec).ok()).collect()
}

/// The number of a `TInt`: an integer that is no bignum and fits an `Int`.
pub(super) fn int(term: &[u8]) -> Option<i64> {
    Decoder::new(term).i64().ok()
}

/// The value of a `TBool`.
pub(super) fn bool(term: &[u8]) -> Option<bool> {
    Decoder::new(term).bool().ok()
}

/// One pass over a term, which shows it in `out` if there is one.
struct Walk<'b> {
    input: &'b [u8],
    pos: usize,
    out: Option<String>,
}

const BREAK: u8 = 0xff;

impl<'b> Walk<'b> {
    fn put(&mut self, text: impl FnOnce() -> String) {
        if let Some(out) = &mut self.out {
            out.push_str(&text());
        }
    }

    fn peek(&self) -> Result<u8, String> {
        let next = self.input.get(self.pos).copied();
        next.ok_or_else(|| "end of input".to_string())
    }

    fn take(&mut self, len: u64) -> Result<&'b [u8], String> {
        let rest = &self.input[self.pos..];
        let taken = usize::try_from(len).ok().and_then(|len| rest.get(..len));
        let taken = taken.ok_or("end of input")?;
        self.pos += taken.len();
        Ok(taken)
    }

    /// Major type, additional information and argument of the next head. The argument is 0
    /// where the additional information is 31.
    fn head(&mut self) -> Result<(u8, u8, u64), String> {
        let first = self.take(1)?[0];
        let (major, info) = (first >> 5, first & 0x1f);
        let argument = match info {
            0..=23 => u64::from(info),
            24..=27 => {
                let bytes = self.take(1 << (info - 24))?;
                bytes.iter().fold(0, |n, byte| (n << 8) | u64::from(*byte))
            }
            31 => 0,
            _ => return Err("invalid token encoding".to_string()),
        };
        Ok((major, info, argument))
    }

    /// Whether a container goes on: `left` elements of a definite one, or until the break.
    fn goes_on(&mut self, left: &mut Option<u64>) -> Result<bool, String> {
        match left {
            Some(0) => Ok(false),
            Some(left) => {
                *left -= 1;
                Ok(true)
            }
            None if self.peek()? == BREAK => {
                self.pos += 1;
                Ok(false)
            }
            None => Ok(true),
        }
    }

    /// The bytes of a string of type `major`. The chunks of an indefinite one are definite,
    /// and each is checked by itself.
    fn string(
        &mut self,
        major: u8,
        len: Option<u64>,
        check: fn(&[u8]) -> Result<(), String>,
    ) -> Result<Vec<u8>, String> {
        if let Some(len) = len {
            let bytes = self.take(len)?;
            check(bytes)?;
            return Ok(bytes.to_vec());
        }
        let mut all = Vec::new();
        while self.goes_on(&mut None)? {
            let (chunk, info, len) = self.head()?;
            if chunk != major || info == 31 {
                return Err("expected a chunk of a string".to_string());
            }
            let bytes = self.take(len)?;
            check(bytes)?;
            all.extend_from_slice(bytes);
        }
        Ok(all)
    }

    /// The next term. `argument` says that it is shown as the argument of a constructor,
    /// so in parentheses unless it is a constructor alone.
    ///
    /// Nesting is bounded only by the length of the message, as in Haskell.
    fn term(&mut self, argument: bool) -> Result<(), String> {
        dugite_primitives::grow(|| self.term_here(argument))
    }

    fn term_here(&mut self, argument: bool) -> Result<(), String> {
        let first = self.peek()?;
        if first == 0xf6 {
            self.pos += 1;
            self.put(|| "TNull".to_string());
            return Ok(());
        }
        if argument {
            self.put(|| "(".to_string());
        }
        let (major, info, value) = self.head()?;
        let definite = (info != 31).then_some(value);
        // The constructor of an indefinite string, list or map has an `I`.
        let i = if definite.is_some() { "" } else { "I" };
        match major {
            0 | 1 | 6 if definite.is_none() => return Err("invalid token encoding".to_string()),
            0 => self.put(|| show_integer(i128::from(value))),
            1 => self.put(|| show_integer(-1 - i128::from(value))),
            2 => {
                let bytes = self.string(major, definite, |_| Ok(()))?;
                self.put(|| {
                    let text = haskell_show_str(bytes.iter().map(|byte| char::from(*byte)));
                    format!("TBytes{i} {text}")
                });
            }
            3 => {
                let bytes = self.string(major, definite, |bytes| {
                    std::str::from_utf8(bytes)
                        .map(|_| ())
                        .map_err(|_| "invalid UTF8-encoded string".to_string())
                })?;
                self.put(|| {
                    let text = String::from_utf8_lossy(&bytes);
                    format!("TString{i} {}", haskell_show_str(text.chars()))
                });
            }
            4 | 5 => {
                let name = if major == 4 { "TList" } else { "TMap" };
                self.put(|| format!("{name}{i} ["));
                let (mut left, mut separator) = (definite, "");
                while self.goes_on(&mut left)? {
                    self.put(|| separator.to_string());
                    separator = ",";
                    if major == 4 {
                        self.term(false)?;
                    } else {
                        self.put(|| "(".to_string());
                        self.term(false)?;
                        self.put(|| ",".to_string());
                        self.term(false)?;
                        self.put(|| ")".to_string());
                    }
                }
                self.put(|| "]".to_string());
            }
            // `TypeInteger`: a bignum by its one-byte tag, whose bytes have a definite length.
            6 if first == 0xc2 || first == 0xc3 => {
                let (major, info, len) = self.head()?;
                if major != 2 || info == 31 {
                    return Err("expected integer".to_string());
                }
                let bytes = self.take(len)?;
                self.put(|| {
                    let value = BigInt::from_bytes_be(num_bigint::Sign::Plus, bytes);
                    let value = if first == 0xc2 {
                        value
                    } else {
                        -(value + 1u32)
                    };
                    format!("TInteger {}", signed(value.to_string()))
                });
            }
            6 => {
                self.put(|| format!("TTagged {value} "));
                self.term(true)?;
            }
            _ => match info {
                20 => self.put(|| "TBool False".to_string()),
                21 => self.put(|| "TBool True".to_string()),
                25 => {
                    let shown = || haskell_show_float(half(value as u16));
                    self.put(|| format!("THalf {}", signed(shown())));
                }
                26 => {
                    let shown = || haskell_show_float(f32::from_bits(value as u32));
                    self.put(|| format!("TFloat {}", signed(shown())));
                }
                27 => {
                    let shown = || haskell_show_double(f64::from_bits(value));
                    self.put(|| format!("TDouble {}", signed(shown())));
                }
                31 => return Err("unexpected break".to_string()),
                _ => self.put(|| format!("TSimple {value}")),
            },
        }
        if argument {
            self.put(|| ")".to_string());
        }
        Ok(())
    }
}

/// A `TInt` if `value` fits an `Int`, or else a `TInteger`.
fn show_integer(value: i128) -> String {
    let name = if i64::try_from(value).is_ok() {
        "TInt"
    } else {
        "TInteger"
    };
    format!("{name} {}", signed(value.to_string()))
}

/// A number as the argument of a constructor: a negative one is in parentheses.
fn signed(number: String) -> String {
    if number.starts_with('-') {
        format!("({number})")
    } else {
        number
    }
}

/// The value of a half-precision float. Each of them is an `f32`.
fn half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 == 0 { 1.0 } else { -1.0 };
    let (exponent, fraction) = (i32::from((bits >> 10) & 0x1f), f32::from(bits & 0x3ff));
    sign * match exponent {
        0 => fraction * 2f32.powi(-24),
        31 if fraction == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1024.0 + fraction) * 2f32.powi(exponent - 25),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &[u8]) -> Result<String, String> {
        let mut dec = Decoder::new(bytes);
        let term = next_term(&mut dec)?;
        assert_eq!(term, bytes, "all of it is one term");
        assert_eq!(dec.position(), bytes.len());
        Ok(show(term))
    }

    /// Derived `Show`: `showsPrec 11` for an argument, 0 inside a list or a pair.
    #[test]
    fn a_term_is_shown_as_haskell_shows_it() {
        for (bytes, shown) in [
            (&[0x18, 0x2a][..], "TInt 42"),
            (&[0x20], "TInt (-1)"),
            (
                &[0x1b, 0x7f, 255, 255, 255, 255, 255, 255, 255],
                "TInt 9223372036854775807",
            ),
            (
                &[0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0],
                "TInteger 9223372036854775808",
            ),
            (
                &[0x3b, 0x7f, 255, 255, 255, 255, 255, 255, 255],
                "TInt (-9223372036854775808)",
            ),
            (
                &[0x3b, 0x80, 0, 0, 0, 0, 0, 0, 0],
                "TInteger (-9223372036854775809)",
            ),
            (&[0xc2, 0x41, 0x0f], "TInteger 15"),
            (&[0xc2, 0x40], "TInteger 0"),
            (&[0xc3, 0x41, 0x0f], "TInteger (-16)"),
            // Tag 2 in two bytes is a tag like any other.
            (&[0xd8, 0x02, 0x41, 0x0f], r#"TTagged 2 (TBytes "\SI")"#),
            (&[0x43, 0x00, 0xff, 0x31], r#"TBytes "\NUL\255\&1""#),
            (&[0x5f, 0x41, b'a', 0x41, b'b', 0xff], r#"TBytesI "ab""#),
            (&[0x62, 0xc3, 0xa9], r#"TString "\233""#),
            (&[0x7f, 0x61, b'"', 0xff], r#"TStringI "\"""#),
            (&[0x80], "TList []"),
            (&[0x82, 0x01, 0xf4], "TList [TInt 1,TBool False]"),
            (&[0x9f, 0x81, 0xf6, 0xff], "TListI [TList [TNull]]"),
            (
                &[0xa2, 0x01, 0x20, 0x02, 0xf5],
                "TMap [(TInt 1,TInt (-1)),(TInt 2,TBool True)]",
            ),
            (&[0xbf, 0x01, 0x02, 0xff], "TMapI [(TInt 1,TInt 2)]"),
            (&[0xc5, 0xc6, 0xf6], "TTagged 5 (TTagged 6 TNull)"),
            (&[0xe0], "TSimple 0"),
            (&[0xf7], "TSimple 23"),
            (&[0xf8, 0x15], "TSimple 21"),
            (&[0xf9, 0x3e, 0x00], "THalf 1.5"),
            (&[0xf9, 0x80, 0x00], "THalf (-0.0)"),
            (&[0xf9, 0x00, 0x01], "THalf 5.9604645e-8"),
            (&[0xf9, 0x7c, 0x00], "THalf Infinity"),
            (&[0xf9, 0x7e, 0x00], "THalf NaN"),
            (&[0xfa, 0x3d, 0xcc, 0xcc, 0xcd], "TFloat 0.1"),
            (&[0xfb, 0xc0, 0x02, 0, 0, 0, 0, 0, 0], "TDouble (-2.25)"),
        ] {
            assert_eq!(read(bytes).unwrap(), shown, "{bytes:02x?}");
        }
    }

    #[test]
    fn what_cborg_does_not_read_is_no_term() {
        for (bytes, what) in [
            (&[][..], "nothing"),
            (&[0x82, 0x01], "a list cut short"),
            (&[0x42, 0x01], "bytes cut short"),
            (&[0x19, 0x01], "a head cut short"),
            (&[0x1c], "additional information 28"),
            (&[0x1f], "an indefinite integer"),
            (&[0xdf, 0x01], "an indefinite tag"),
            (&[0xff], "a break alone"),
            (&[0x61, 0xff], "a text that is not UTF-8"),
            (
                &[0x7f, 0x61, 0xc3, 0x61, 0xa9, 0xff],
                "a character over two chunks",
            ),
            (&[0x5f, 0x61, b'a', 0xff], "a text among bytes"),
            (&[0x5f, 0x5f, 0xff, 0xff], "an indefinite chunk"),
            (
                &[0xc2, 0x5f, 0x41, 0x01, 0xff],
                "a bignum of indefinite length",
            ),
            (&[0xc2, 0x01], "a bignum that is not bytes"),
            (&[0xbf, 0x01, 0xff], "a key without a value"),
            (
                &[0x9b, 255, 255, 255, 255, 255, 255, 255, 255],
                "a list of 2^64 - 1",
            ),
        ] {
            assert!(read(bytes).is_err(), "{what}");
        }
    }

    /// Deeper than the mux lets through: as deep as 5760 bytes can be, on the 2 MiB stack of
    /// a test thread. The tag `d7` is also what makes the longest text.
    #[test]
    fn a_deep_term_does_not_overflow_the_stack() {
        const DEPTH: usize = 5759;
        let shown = read(&[vec![0xd7; DEPTH], vec![0xf6]].concat()).unwrap();
        let open = "TTagged 23 (".repeat(DEPTH - 1);
        let expected = format!("{open}TTagged 23 TNull{}", ")".repeat(DEPTH - 1));
        assert!(shown == expected);
        assert!(shown.len() <= (DEPTH + 1) * MAX_SHOWN_PER_BYTE);
        let lists = read(&[vec![0x81; DEPTH], vec![0x01]].concat()).unwrap();
        assert!(lists == format!("{}TInt 1{}", "TList [".repeat(DEPTH), "]".repeat(DEPTH)));
        for head in [0xd7, 0x81, 0x9f, 0xbf] {
            assert!(
                read(&vec![head; DEPTH]).is_err(),
                "{head:02x} without an end"
            );
        }
    }
}
