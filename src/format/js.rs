//! What JavaScript did for the TypeScript build, where Rust differs: number to text,
//! `Math.round`, `toFixed`, string lengths in UTF-16 units, `\s` and `trim`, accent
//! folding and `localeCompare`. Answers keep their exact text across the port.

use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

/// `Math.round`: halves go up, also below zero (-2.5 → -2).
pub fn round(x: f64) -> f64 {
    if !x.is_finite() || x.fract() == 0.0 {
        return x;
    }
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// `String(x)` for a number: no `.0` on integers, exponents past 1e21 and below 1e-6.
pub fn num(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x == 0.0 {
        return "0".into();
    }
    if x.abs() >= 1e21 || x.abs() < 1e-6 {
        let text = format!("{x:e}");
        return match text.split_once('e') {
            Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
            _ => text,
        };
    }
    format!("{x}")
}

/// `x.toFixed(digits)`: the exact value rounded half up (Rust's `{:.N}` rounds ties to even).
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return num(x);
    }
    // Exact digits well past the cut, so a tie is seen as one.
    let exact = format!("{:.*}", digits + 40, x.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut kept: Vec<u8> = int.bytes().chain(frac.bytes().take(digits)).collect();
    if frac.as_bytes().get(digits).is_some_and(|d| *d >= b'5') {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let split = kept.len() - digits;
    let mut out = String::from(if x < 0.0 { "-" } else { "" });
    out.push_str(std::str::from_utf8(&kept[..split]).unwrap());
    if digits > 0 {
        out.push('.');
        out.push_str(std::str::from_utf8(&kept[split..]).unwrap());
    }
    out
}

/// `s.length`: UTF-16 code units.
pub fn units(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The longest start of `s` within `n` UTF-16 units (`s.slice(0, n)`, without
/// splitting a character JavaScript would have cut in half).
pub fn slice_units(s: &str, n: usize) -> &str {
    let mut used = 0;
    for (at, c) in s.char_indices() {
        used += c.len_utf16();
        if used > n {
            return &s[..at];
        }
    }
    s
}

/// JavaScript's `\s`: WhiteSpace and LineTerminator.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `s.trim()`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `s.replace(/\s+/g, ' ').trim()`.
pub fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut gap = false;
    for c in trim(s).chars() {
        if is_space(c) {
            gap = true;
        } else {
            if gap {
                out.push(' ');
                gap = false;
            }
            out.push(c);
        }
    }
    out
}

static DIACRITIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Diacritic}").unwrap());

/// Lowercase without accents, for matching user queries against design text.
pub fn fold(text: &str) -> String {
    let nfd: String = text.nfd().collect();
    DIACRITIC.replace_all(&nfd, "").to_lowercase()
}

/// ICU's root order for ASCII marks: spaces, punctuation, symbols, then `$`.
const MARKS: &str = "\t\n\u{0B}\u{0C}\r _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// Primary weight of a character: marks, other symbols, digits, then letters
/// (case and accents ignored).
fn primary(c: char) -> (u8, u32) {
    if let Some(at) = MARKS.find(c) {
        return (0, at as u32);
    }
    if c.is_ascii_digit() {
        return (2, c as u32);
    }
    if !c.is_alphanumeric() {
        return (1, c as u32);
    }
    let base = fold(c.encode_utf8(&mut [0; 4])).chars().next().unwrap_or(c);
    (if c.is_numeric() { 2 } else { 3 }, base as u32)
}

/// `a.localeCompare(b)` in the root locale, closely enough for names in a list:
/// marks before digits before letters, then accents, then lowercase before uppercase.
pub fn collate(a: &str, b: &str) -> Ordering {
    let key = |s: &str| s.chars().map(primary).collect::<Vec<_>>();
    key(a)
        .cmp(&key(b))
        .then_with(|| {
            let accents = |s: &str| s.to_lowercase().chars().collect::<Vec<_>>();
            accents(a).cmp(&accents(b))
        })
        .then_with(|| {
            let case = |s: &str| s.chars().map(|c| c.is_uppercase()).collect::<Vec<_>>();
            case(a).cmp(&case(b))
        })
        .then_with(|| a.cmp(b))
}

/// `Date.prototype.toISOString()` for a time since the epoch, in milliseconds.
pub fn iso(ms: f64) -> String {
    let ms = ms as i64;
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_and_prints_numbers_as_javascript_does() {
        assert_eq!(
            [
                round(62.5),
                round(-2.5),
                round(0.49999999999999994),
                round(1.4)
            ],
            [63.0, -2.0, 0.0, 1.0]
        );
        assert_eq!(num(8.0), "8");
        assert_eq!(num(12.5), "12.5");
        assert_eq!(num(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(num(-0.0), "0");
        assert_eq!(num(1e21), "1e+21");
        assert_eq!(num(1.5e-7), "1.5e-7");
        assert_eq!(num(1e20), "100000000000000000000");
        assert_eq!(num(f64::NAN), "NaN");
    }

    #[test]
    fn to_fixed_rounds_exact_ties_up() {
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(0.0625, 3), "0.063");
        assert_eq!(to_fixed(1.005, 2), "1.00"); // 1.005 is 1.00499… in binary
        assert_eq!(to_fixed(0.5, 3), "0.500");
        assert_eq!(to_fixed(9.9995, 3), "9.999"); // 9.99949…
        assert_eq!(to_fixed(0.9999, 3), "1.000");
        assert_eq!(to_fixed(-1.5, 0), "-2");
        assert_eq!(to_fixed(2.0, 3), "2.000");
    }

    #[test]
    fn measures_and_cuts_text_in_utf16_units() {
        assert_eq!(units("aé😀"), 4);
        assert_eq!(slice_units("ab😀c", 3), "ab");
        assert_eq!(slice_units("abc", 9), "abc");
        assert_eq!(collapse(" \u{A0}a \t\n b\u{FEFF}"), "a b");
        assert_eq!(trim("\u{FEFF} x \u{2003}"), "x");
        // NEL is White_Space for Rust, not for JavaScript.
        assert_eq!(trim("\u{85}x"), "\u{85}x");
    }

    #[test]
    fn sorts_names_like_locale_compare() {
        let mut names = vec![
            "Ébène",
            "Old",
            "Brand/Secondary",
            "brand/primary",
            "brand-accent",
            "Text 2",
            "Text 10",
            "apple",
            "Apple",
            "2b",
            "_x",
        ];
        names.sort_by(|a, b| collate(a, b));
        assert_eq!(
            names,
            [
                "_x",
                "2b",
                "apple",
                "Apple",
                "brand-accent",
                "brand/primary",
                "Brand/Secondary",
                "Ébène",
                "Old",
                "Text 10",
                "Text 2"
            ]
        );
    }

    #[test]
    fn formats_times_as_to_iso_string() {
        assert_eq!(iso(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_796_028_380_057.0), "2026-11-30T08:46:20.057Z");
    }
}
