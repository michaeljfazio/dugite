//! Haskell's `show` for strings and floating-point numbers, for text that must be the one
//! cardano-node or cardano-cli writes.

/// Haskell `show :: Double -> String`.
pub fn haskell_show_double(x: f64) -> String {
    show_float(x, &double_digits(x.abs()))
}

/// The shortest digits that round-trip, as `{:e}` prints them. Haskell's `floatToDigits` does not
/// take a number that lies exactly on the edge of what rounds to `x`: for 1e23 Rust prints 1e23 and
/// Haskell 9.999999999999999e22.
fn double_digits(x: f64) -> String {
    let shortest = format!("{x:e}");
    // Outside of this range a number on the edge has more than the 17 digits that are enough.
    let edges = 9_007_199_254_740_992.0..1e40;
    if !edges.contains(&x) || is_inside(&shortest, x) {
        return shortest;
    }
    (0..17)
        .map(|decimals| format!("{x:.decimals$e}"))
        .find(|digits| is_inside(digits, x))
        .unwrap_or(shortest)
}

/// Whether the numbers just below and just above the integer `digits` round to `x` too.
fn is_inside(digits: &str, x: f64) -> bool {
    let read = || {
        let (mantissa, exponent) = digits.split_once('e')?;
        let decimals = mantissa.split_once('.').map_or(0, |(_, d)| d.len());
        let integer: u64 = mantissa.replace('.', "").parse().ok()?;
        let exponent = exponent.parse::<i64>().ok()? - decimals as i64 - 41;
        // `x` is below 10^40, so this moves the integer by less than 1.
        let above: f64 = format!("{integer}{:040}1e{exponent}", 0).parse().ok()?;
        let below = integer.checked_sub(1)?;
        let below: f64 = format!("{below}{}e{exponent}", "9".repeat(41))
            .parse()
            .ok()?;
        Some(above == x && below == x)
    };
    read().unwrap_or(false)
}

/// Haskell `show :: Float -> String`: the digits that are enough for a `Float`.
pub fn haskell_show_float(x: f32) -> String {
    show_float(f64::from(x), &format!("{:e}", x.abs()))
}

/// `x` with the digits of `scientific`, its absolute value as `{:e}` prints it.
fn show_float(x: f64, scientific: &str) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let (mantissa, exp) = scientific.split_once('e').unwrap_or((scientific, "0"));
    let exp: i64 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if digits == "0" {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    haskell_generic_float(x.is_sign_negative(), &digits, exp + 1)
}

/// `formatRealFloat FFGeneric Nothing` / `formatScientific Generic Nothing`
/// for `0.digits * 10^e`.
pub fn haskell_generic_float(negative: bool, digits: &str, e: i64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haskell_double_rendering() {
        assert_eq!(haskell_show_double(1.5), "1.5");
        assert_eq!(haskell_show_double(0.5), "0.5");
        assert_eq!(haskell_show_double(0.05), "5.0e-2");
        assert_eq!(haskell_show_double(-2.25), "-2.25");
        assert_eq!(haskell_show_double(12345678.5), "1.23456785e7");
        assert_eq!(haskell_show_double(1234567.5), "1234567.5");
        assert_eq!(haskell_show_double(f64::NAN), "NaN");
        // On the edge: Rust prints 1e23, 5e22 and -1e23.
        assert_eq!(haskell_show_double(1e23), "9.999999999999999e22");
        assert_eq!(haskell_show_double(5e22), "4.9999999999999996e22");
        assert_eq!(haskell_show_double(-1e23), "-9.999999999999999e22");
        assert_eq!(haskell_show_double(1e22), "1.0e22");
        assert_eq!(haskell_show_double(1e24), "1.0e24");
        assert_eq!(haskell_show_double(f64::NEG_INFINITY), "-Infinity");
    }

    /// `Float` needs fewer digits than the same number as a `Double`.
    #[test]
    fn haskell_float_rendering() {
        assert_eq!(haskell_show_float(0.1), "0.1");
        assert_eq!(haskell_show_float(-1.5), "-1.5");
        assert_eq!(haskell_show_float(16_777_216.0), "1.6777216e7");
    }

    #[test]
    fn haskell_string_show() {
        assert_eq!(haskell_show_str("abc".chars()), "\"abc\"");
        assert_eq!(haskell_show_str("\u{1}A\n".chars()), "\"\\SOHA\\n\"");
        assert_eq!(haskell_show_str("\u{e9}1".chars()), "\"\\233\\&1\"");
        assert_eq!(haskell_show_str("\u{e}H".chars()), "\"\\SO\\&H\"");
    }
}
