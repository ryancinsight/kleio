use crate::core::common::types::value::{cmp_signed_float, cmp_unsigned_float};
use serde_json::Number;
use std::cmp::Ordering;
use std::sync::OnceLock;

// Cargo can unify serde_json's features through another downstream dependency.
// Detect the provider's representation once, rather than assuming a feature
// declared by this crate describes the actual compiled provider.
fn arbitrary_precision() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| Number::from_u128(u128::MAX).is_some())
}

pub(super) fn hash<H: std::hash::Hasher>(n: &Number, state: &mut H) {
    use std::hash::Hash;

    if arbitrary_precision() {
        // In arbitrary_precision mode, serde_json::Number equality compares the stored decimal token.
        0u8.hash(state);
        n.to_string().hash(state);
        return;
    }
    if let Some(u) = n.as_u64() {
        1u8.hash(state);
        u.hash(state);
    } else if let Some(i) = n.as_i64() {
        2u8.hash(state);
        i.hash(state);
    } else if let Some(f) = n.as_f64() {
        // In default mode, serde_json::Number compares f64 with IEEE `==`, where -0.0 == 0.0.
        // Canonicalize signed zero to +0.0 so equal numbers always hash identically.
        3u8.hash(state);
        let canonical = if f == 0.0 { 0.0_f64 } else { f };
        canonical.to_bits().hash(state);
    } else {
        4u8.hash(state);
        n.to_string().hash(state);
    }
}

pub(super) fn cmp(a: &Number, b: &Number) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    if arbitrary_precision() {
        // In this provider mode Display is the stored scalar decimal token,
        // not a binary64 conversion or serialization of a JSON subtree. The
        // public Number API exposes no feature-independent borrowed token;
        // allocation is limited to these two scalar lexemes in this mode.
        return cmp_decimal_tokens(&a.to_string(), &b.to_string());
    }
    match (a.as_i64(), a.as_u64(), b.as_i64(), b.as_u64()) {
        (Some(ai), _, Some(bi), _) => ai.cmp(&bi),
        (_, Some(au), _, Some(bu)) => au.cmp(&bu),
        (Some(_), _, _, Some(_)) => Ordering::Less,
        (_, Some(_), Some(_), _) => Ordering::Greater,
        (Some(ai), _, None, None) => cmp_signed_float(ai, b.as_f64().expect("finite JSON float"))
            .expect("finite JSON float")
            .then(Ordering::Less),
        (None, Some(au), None, None) => {
            cmp_unsigned_float(au, b.as_f64().expect("finite JSON float"))
                .expect("finite JSON float")
                .then(Ordering::Less)
        }
        (None, None, Some(bi), _) => cmp_signed_float(bi, a.as_f64().expect("finite JSON float"))
            .expect("finite JSON float")
            .reverse()
            .then(Ordering::Greater),
        (None, None, None, Some(bu)) => {
            cmp_unsigned_float(bu, a.as_f64().expect("finite JSON float"))
                .expect("finite JSON float")
                .reverse()
                .then(Ordering::Greater)
        }
        (None, None, None, None) => a
            .as_f64()
            .expect("finite JSON float")
            .partial_cmp(&b.as_f64().expect("finite JSON float"))
            .expect("finite JSON floats"),
    }
}

/// Compare exact decimal magnitude using the adjusted leading-digit exponent,
/// then digits padded with trailing zero. Equal numeric values are ordered by
/// integer-vs-fraction/exponent token kind and finally their stored lexeme;
/// that tie-break agrees with arbitrary-precision Number's lexical equality.
fn cmp_decimal_tokens(a: &str, b: &str) -> Ordering {
    let x = DecimalToken::new(a);
    let y = DecimalToken::new(b);
    x.sign()
        .cmp(&y.sign())
        .then_with(|| {
            if x.sign() == 0 {
                return Ordering::Equal;
            }
            let magnitude = x.cmp_magnitude(&y);
            if x.negative {
                magnitude.reverse()
            } else {
                magnitude
            }
        })
        .then_with(|| x.non_integer.cmp(&y.non_integer))
        .then_with(|| a.cmp(b))
}

struct DecimalToken<'a> {
    negative: bool,
    mantissa: &'a str,
    exponent: Exponent<'a>,
    leading: usize,
    zero: bool,
    offset: i128,
    non_integer: bool,
}
impl<'a> DecimalToken<'a> {
    fn new(text: &'a str) -> Self {
        let negative = text.starts_with('-');
        let unsigned = text.strip_prefix('-').unwrap_or(text);
        let split = unsigned.find(['e', 'E']);
        let (mantissa, exponent) =
            split.map_or((unsigned, "0"), |i| (&unsigned[..i], &unsigned[i + 1..]));
        let dot = mantissa.find('.');
        let integer_digits = dot.unwrap_or(mantissa.len());
        let digit_count = mantissa.len() - usize::from(dot.is_some());
        let leading = mantissa.bytes().filter(|&c| c != b'.').take_while(|&c| c == b'0').count();
        Self {
            negative,
            mantissa,
            exponent: Exponent::new(exponent),
            leading,
            zero: leading == digit_count,
            offset: integer_digits as i128 - leading as i128 - 1,
            non_integer: split.is_some() || dot.is_some(),
        }
    }
    fn sign(&self) -> i8 {
        if self.zero {
            0
        } else if self.negative {
            -1
        } else {
            1
        }
    }
    fn digits(&self) -> impl Iterator<Item = u8> + '_ {
        self.mantissa.bytes().filter(|&c| c != b'.').skip(self.leading)
    }
    fn cmp_magnitude(&self, other: &Self) -> Ordering {
        // Offsets are bounded by addressable token lengths; saturation of the
        // exponent difference cannot change its sign after adding offsets.
        let exponent_diff =
            self.exponent.difference(&other.exponent).saturating_add(self.offset - other.offset);
        exponent_diff.cmp(&0).then_with(|| {
            let mut a = self.digits();
            let mut b = other.digits();
            loop {
                let (x, y) = (a.next(), b.next());
                if x.is_none() && y.is_none() {
                    return Ordering::Equal;
                }
                let order = x.unwrap_or(b'0').cmp(&y.unwrap_or(b'0'));
                if !order.is_eq() {
                    return order;
                }
            }
        })
    }
}

struct Exponent<'a> {
    negative: bool,
    digits: &'a str,
}
impl<'a> Exponent<'a> {
    fn new(text: &'a str) -> Self {
        let negative = text.starts_with('-');
        let digits = text
            .strip_prefix('-')
            .or_else(|| text.strip_prefix('+'))
            .unwrap_or(text)
            .trim_start_matches('0');
        Self { negative: negative && !digits.is_empty(), digits }
    }
    fn magnitude(&self) -> i128 {
        self.digits.bytes().fold(0i128, |acc, digit| {
            acc.saturating_mul(10).saturating_add(i128::from(digit - b'0'))
        })
    }
    fn difference(&self, other: &Self) -> i128 {
        if self.negative != other.negative {
            let sum = self.magnitude().saturating_add(other.magnitude());
            return if self.negative { -sum } else { sum };
        }
        let order =
            self.digits.len().cmp(&other.digits.len()).then_with(|| self.digits.cmp(other.digits));
        let diff = match order {
            Ordering::Equal => 0,
            Ordering::Greater => magnitude_difference(self.digits, other.digits),
            Ordering::Less => -magnitude_difference(other.digits, self.digits),
        };
        if self.negative {
            -diff
        } else {
            diff
        }
    }
}

/// Subtract arbitrary decimal exponents before saturation. Unlike parsing
/// each exponent into a fixed integer, this preserves close differences
/// (e.g. 10^100 + 1 minus 10^100) exactly even when both exceed i128.
fn magnitude_difference(larger: &str, smaller: &str) -> i128 {
    let mut b = smaller.bytes().rev();
    let mut borrow = 0i32;
    let mut place = 1i128;
    let mut result = 0i128;
    for digit in larger.bytes().rev() {
        let mut difference =
            i32::from(digit - b'0') - i32::from(b.next().unwrap_or(b'0') - b'0') - borrow;
        borrow = i32::from(difference < 0);
        difference += 10 * borrow;
        result = result.saturating_add(i128::from(difference).saturating_mul(place));
        place = place.saturating_mul(10);
    }
    debug_assert_eq!(borrow, 0);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arbitrary_decimal_token_order_does_not_round_or_overflow() {
        for (a, b, order) in [
            ("9007199254740993.0", "9007199254740993.1", Ordering::Less),
            ("-9007199254740993.1", "-9007199254740993.0", Ordering::Less),
            ("1", "1.0", Ordering::Less),
            ("0.0", "-0.0", Ordering::Greater),
            (
                "1e1000000000000000000000000000000000000000",
                "10e999999999999999999999999999999999999999",
                Ordering::Greater,
            ),
            (
                "1e-1000000000000000000000000000000000000000",
                "1e-999999999999999999999999999999999999999",
                Ordering::Less,
            ),
            (
                "100e1000000000000000000000000000000000000000",
                "1e1000000000000000000000000000000000000001",
                Ordering::Greater,
            ),
            (
                "1.00000000000000000000000000000000000001",
                "1.00000000000000000000000000000000000002",
                Ordering::Less,
            ),
        ] {
            assert_eq!(cmp_decimal_tokens(a, b), order, "{a} vs {b}");
            assert_eq!(cmp_decimal_tokens(b, a), order.reverse());
        }
    }
}
