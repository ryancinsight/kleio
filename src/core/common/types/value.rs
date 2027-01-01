use super::column_type::ColumnType;
use std::cmp::Ordering; // Required for Ordering::Equal

/// Represents a value that can be stored in the database.
///
/// This enum encompasses all the data types that the database can handle,
/// including integers, floating-point numbers, text, booleans, binary data,
/// vectors for similarity search, and null values.
///
/// Equality preserves the variant (and IEEE equality for floats and vectors).
/// Mixed integer/float ordering compares their exact numerical values, breaking
/// ties with integer before float so ordering equality agrees with value equality.
/// Unequal vectors, unequal JSON values, and other incompatible types are unordered. SQL predicates
/// implement their own numeric coercion rather than this representation order.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Value {
    /// A 64-bit signed integer value
    Integer(i64),
    /// A 64-bit floating-point value
    Float(f64),
    /// A UTF-8 text string
    Text(String),
    /// A boolean value (true or false)
    Boolean(bool),
    /// Binary large object (arbitrary byte data)
    Blob(Vec<u8>),
    /// A vector of 32-bit floating-point numbers for similarity search
    Vector(Vec<f32>),
    /// Represents a null/missing value
    Null,
    Decimal(super::Decimal),
    Date(super::SqlDate),
    Time(super::SqlTime),
    Timestamp(super::SqlTimestamp),
    TimestampTz(super::SqlTimestampTz),
    Interval(super::SqlInterval),
    Uuid([u8; 16]),
    Json(serde_json::Value),
}

impl Value {
    /// Returns the data type of this value.
    ///
    /// # Examples
    ///
    /// ```
    /// use kleio::Value;
    /// use kleio::core::common::types::ColumnType;
    ///
    /// let val = Value::Integer(42);
    /// assert_eq!(val.get_type(), ColumnType::Integer);
    /// ```
    #[must_use]
    pub const fn get_type(&self) -> ColumnType {
        match self {
            Self::Integer(_) => ColumnType::Integer,
            Self::Float(_) => ColumnType::Float,
            Self::Text(_) => ColumnType::Text,
            Self::Boolean(_) => ColumnType::Boolean,
            Self::Blob(_) => ColumnType::Blob,
            Self::Vector(_) => ColumnType::Vector(None), // Or determine dimension if stored
            Self::Null => ColumnType::Null,
            Self::Decimal(value) => ColumnType::Decimal(value.inferred_type()),
            Self::Date(_) => ColumnType::Date,
            Self::Time(_) => ColumnType::Time,
            Self::Timestamp(_) => ColumnType::Timestamp,
            Self::TimestampTz(_) => ColumnType::TimestampTz,
            Self::Interval(_) => ColumnType::Interval,
            Self::Uuid(_) => ColumnType::Uuid,
            Self::Json(_) => ColumnType::Jsonb,
        }
    }
}

/// Exact ordering between an `i64` and an `f64`. Returns `None` if `b` is NaN.
#[must_use]
pub(crate) fn cmp_signed_float(a: i64, b: f64) -> Option<Ordering> {
    if b.is_nan() {
        return None;
    }
    // Both -2^63 and 2^63 are represented exactly in IEEE-754 f64.
    // Note that i64::MAX as f64 rounds UP to 2^63, so comparing against 2^63 directly
    // avoids falsely equating i64::MAX (2^63 - 1) with 2^63.
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    if b < i64::MIN as f64 {
        return Some(Ordering::Greater);
    }
    if b >= TWO_POW_63 {
        return Some(Ordering::Less);
    }
    // `b` is strictly in [i64::MIN, 2^63), so `b.trunc()` is an exact integer in i64 range.
    let b_trunc = b.trunc() as i64;
    match a.cmp(&b_trunc) {
        Ordering::Equal => 0.0_f64.partial_cmp(&b.fract()),
        other => Some(other),
    }
}

/// Exact ordering between a `u64` and a finite `f64`.
#[must_use]
pub(crate) fn cmp_unsigned_float(a: u64, b: f64) -> Option<Ordering> {
    if b.is_nan() {
        return None;
    }
    // 2^64 is represented exactly in IEEE-754 f64.
    const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;
    if b < 0.0 {
        return Some(Ordering::Greater);
    }
    if b >= TWO_POW_64 {
        return Some(Ordering::Less);
    }
    let b_trunc = b.trunc() as u64;
    match a.cmp(&b_trunc) {
        Ordering::Equal => 0.0_f64.partial_cmp(&b.fract()),
        other => Some(other),
    }
}

/// Exact ordering between a `Decimal` and an `f64`. Returns `None` if `b` is NaN.
#[must_use]
pub(crate) fn cmp_decimal_float(a: super::Decimal, b: f64) -> Option<Ordering> {
    if b.is_nan() {
        return None;
    }
    let coeff = a.coefficient();
    if coeff == 0 {
        return 0.0_f64.partial_cmp(&b);
    }
    if b == 0.0 {
        return Some(if coeff > 0 { Ordering::Greater } else { Ordering::Less });
    }
    let a_neg = coeff < 0;
    let b_neg = b.is_sign_negative();
    if a_neg != b_neg {
        return Some(if a_neg { Ordering::Less } else { Ordering::Greater });
    }
    if b.is_infinite() {
        return Some(if b_neg { Ordering::Greater } else { Ordering::Less });
    }

    // Both values are finite and share the same sign; compare exact magnitudes.
    let c: u128 = coeff.unsigned_abs();
    let scale = a.scale();
    let bits = b.abs().to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (m, e) =
        if exp_bits == 0 { (frac, -1074i32) } else { ((1u64 << 52) | frac, exp_bits - 1075) };

    // Decimal magnitude satisfies 10^-38 <= |a| < 10^38 (~ 2^126.23).
    let mag_ord = if e + 52 >= 127 {
        Ordering::Less
    } else if e + 53 <= -127 {
        Ordering::Greater
    } else {
        // Exact comparison of `c * 10^-scale` vs `m * 2^e` <=> `c` vs `m * 5^scale * 2^(e + scale)`.
        // Within bounds, -180 <= e <= 74 and 0 <= scale <= 38, so both sides fit in 320 bits.
        fn shl320(mut limbs: [u64; 5], shift: u32) -> [u64; 5] {
            let word_shift = (shift / 64) as usize;
            let bit_shift = shift % 64;
            if word_shift > 0 {
                for i in (word_shift..5).rev() {
                    limbs[i] = limbs[i - word_shift];
                }
                for limb in &mut limbs[..word_shift.min(5)] {
                    *limb = 0;
                }
            }
            if bit_shift > 0 {
                let mut carry = 0u64;
                for limb in &mut limbs {
                    let next_carry = *limb >> (64 - bit_shift);
                    *limb = (*limb << bit_shift) | carry;
                    carry = next_carry;
                }
            }
            limbs
        }

        fn mul_u128_u64_to_320(x: u128, y: u64) -> [u64; 5] {
            let lo = u128::from(x as u64) * u128::from(y);
            let hi = (x >> 64) * u128::from(y) + (lo >> 64);
            [lo as u64, hi as u64, (hi >> 64) as u64, 0, 0]
        }

        let five_pow = 5u128.pow(u32::from(scale));
        let mut lhs = [c as u64, (c >> 64) as u64, 0, 0, 0];
        let mut rhs = mul_u128_u64_to_320(five_pow, m);
        let p = e + i32::from(scale);
        if p >= 0 {
            rhs = shl320(rhs, p as u32);
        } else {
            lhs = shl320(lhs, (-p) as u32);
        }
        lhs.iter().rev().cmp(rhs.iter().rev())
    };

    Some(if a_neg { mag_ord.reverse() } else { mag_ord })
}

impl PartialOrd for Value {
    /// Compare exact numerical values before representation for mixed numerics.
    /// The tie-break preserves variant-specific equality without losing precision
    /// at integer boundaries; NaN remains unordered.
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a.partial_cmp(b),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b),
            (Self::Integer(a), Self::Float(b)) => {
                cmp_signed_float(*a, *b).map(|order| order.then(Ordering::Less))
            }
            (Self::Float(a), Self::Integer(b)) => {
                cmp_signed_float(*b, *a).map(|order| order.reverse().then(Ordering::Greater))
            }
            (Self::Decimal(a), Self::Decimal(b)) => a.partial_cmp(b),
            (Self::Text(a), Self::Text(b)) => a.partial_cmp(b),
            (Self::Boolean(a), Self::Boolean(b)) => a.partial_cmp(b),
            (Self::Blob(a), Self::Blob(b)) => a.partial_cmp(b),
            // Equal vectors must compare equal; similarity is not a total order.
            (Self::Vector(a), Self::Vector(b)) => (a == b).then_some(Ordering::Equal),
            (Self::Null, Self::Null) => Some(Ordering::Equal),
            (Self::Date(a), Self::Date(b)) => a.partial_cmp(b),
            (Self::Time(a), Self::Time(b)) => a.partial_cmp(b),
            (Self::Timestamp(a), Self::Timestamp(b)) => a.partial_cmp(b),
            (Self::TimestampTz(a), Self::TimestampTz(b)) => a.partial_cmp(b),
            (Self::Interval(a), Self::Interval(b)) => a.partial_cmp(b),
            (Self::Uuid(a), Self::Uuid(b)) => a.partial_cmp(b),
            // JSON has representation equality but no public total order.
            (Self::Json(a), Self::Json(b)) => (a == b).then_some(Ordering::Equal),
            // All other combinations are non-compatible
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn test_integer_float_comparison_precision() {
        // Test case where precision is maintained
        let small_int = Value::Integer(42);
        let float_val = Value::Float(42.5);
        assert_eq!(small_int.partial_cmp(&float_val), Some(Ordering::Less));

        // Test the critical edge case: 2^53 + 1
        // This integer cannot be precisely represented as f64
        let large_int = Value::Integer((1i64 << 53) + 1); // 9_007_199_254_740_993
        let exact_float = Value::Float((1i64 << 53) as f64); // 9_007_199_254_740_992.0

        // The integer should be greater than the float, not equal
        assert_eq!(large_int.partial_cmp(&exact_float), Some(Ordering::Greater));

        // Test the reverse comparison
        assert_eq!(exact_float.partial_cmp(&large_int), Some(Ordering::Less));

        // Test with fractional part
        let float_with_fract = Value::Float(9_007_199_254_740_992.5);
        assert_eq!(large_int.partial_cmp(&float_with_fract), Some(Ordering::Greater));
        assert_eq!(float_with_fract.partial_cmp(&large_int), Some(Ordering::Less));

        // Test edge case where float fractional part makes it larger
        let float_larger = Value::Float(9_007_199_254_740_993.1);
        assert_eq!(large_int.partial_cmp(&float_larger), Some(Ordering::Less));
        assert_eq!(float_larger.partial_cmp(&large_int), Some(Ordering::Greater));
    }

    #[test]
    fn test_large_negative_integer_comparison() {
        // Test large negative integers
        let large_neg_int = Value::Integer(-((1i64 << 53) + 1));
        let neg_float = Value::Float(-((1i64 << 53) as f64));

        assert_eq!(large_neg_int.partial_cmp(&neg_float), Some(Ordering::Less));
        assert_eq!(neg_float.partial_cmp(&large_neg_int), Some(Ordering::Greater));
    }

    #[test]
    fn test_float_bounds_comparison() {
        // Test floats that exceed i64 range
        let max_int = Value::Integer(i64::MAX);
        let large_float = Value::Float(i64::MAX as f64 + 1e20);

        assert_eq!(max_int.partial_cmp(&large_float), Some(Ordering::Less));
        assert_eq!(large_float.partial_cmp(&max_int), Some(Ordering::Greater));

        let min_int = Value::Integer(i64::MIN);
        let small_float = Value::Float(i64::MIN as f64 - 1e20);

        assert_eq!(min_int.partial_cmp(&small_float), Some(Ordering::Greater));
        assert_eq!(small_float.partial_cmp(&min_int), Some(Ordering::Less));
    }

    #[test]
    fn test_nan_comparison() {
        let int_val = Value::Integer(42);
        let nan_val = Value::Float(f64::NAN);

        assert_eq!(int_val.partial_cmp(&nan_val), None);
        assert_eq!(nan_val.partial_cmp(&int_val), None);
    }

    #[test]
    fn test_precise_integer_comparison() {
        // Test integers that can be precisely represented as f64
        let precise_int = Value::Integer(1024);
        let precise_float = Value::Float(1024.0);

        assert_ne!(precise_int, precise_float);
        assert_eq!(precise_int.partial_cmp(&precise_float), Some(Ordering::Less));
        assert_eq!(precise_float.partial_cmp(&precise_int), Some(Ordering::Greater));

        let precise_float_larger = Value::Float(1024.1);
        assert_eq!(precise_int.partial_cmp(&precise_float_larger), Some(Ordering::Less));
        assert_eq!(precise_float_larger.partial_cmp(&precise_int), Some(Ordering::Greater));
    }

    #[test]
    fn test_cmp_decimal_float_boundaries_and_subnormals() {
        use crate::core::common::types::Decimal;

        let dec = |s: &str| Decimal::parse_literal(s).unwrap();

        // NaN, +/-Infinity, +/-0.0
        assert_eq!(cmp_decimal_float(dec("0"), f64::NAN), None);
        assert_eq!(cmp_decimal_float(dec("1.5"), f64::NAN), None);
        assert_eq!(cmp_decimal_float(dec("0.00"), -0.0), Some(Ordering::Equal));
        assert_eq!(cmp_decimal_float(dec("0.00"), 0.0), Some(Ordering::Equal));
        assert_eq!(cmp_decimal_float(dec("0.01"), -0.0), Some(Ordering::Greater));
        assert_eq!(cmp_decimal_float(dec("-0.01"), -0.0), Some(Ordering::Less));
        assert_eq!(
            cmp_decimal_float(dec("99999999999999999999999999999999999999"), f64::INFINITY),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp_decimal_float(dec("-99999999999999999999999999999999999999"), f64::NEG_INFINITY),
            Some(Ordering::Greater)
        );

        // Subnormals and extreme small decimals (10^-38)
        let min_pos_dec = dec("0.00000000000000000000000000000000000001");
        let min_neg_dec = dec("-0.00000000000000000000000000000000000001");
        assert_eq!(cmp_decimal_float(min_pos_dec, f64::from_bits(1)), Some(Ordering::Greater));
        assert_eq!(cmp_decimal_float(min_pos_dec, f64::MIN_POSITIVE), Some(Ordering::Greater));
        assert_eq!(cmp_decimal_float(min_neg_dec, -f64::from_bits(1)), Some(Ordering::Less));
        assert_eq!(cmp_decimal_float(min_neg_dec, -f64::MIN_POSITIVE), Some(Ordering::Less));
        // 2^-127 (~5.88e-39) < 1e-38 < 2^-126 (~1.175e-38)
        assert_eq!(cmp_decimal_float(min_pos_dec, 2.0_f64.powi(-127)), Some(Ordering::Greater));
        assert_eq!(cmp_decimal_float(min_pos_dec, 2.0_f64.powi(-126)), Some(Ordering::Less));

        // Extreme large decimals (10^38 - 1) vs 2^127 and f64::MAX
        let max_dec = dec("99999999999999999999999999999999999999");
        assert_eq!(cmp_decimal_float(max_dec, 2.0_f64.powi(127)), Some(Ordering::Less));
        assert_eq!(cmp_decimal_float(max_dec, f64::MAX), Some(Ordering::Less));
        assert_eq!(cmp_decimal_float(max_dec, 2.0_f64.powi(126)), Some(Ordering::Greater));

        // Exact binary fraction at max scale=38: 2^-38 = 5^38 * 10^-38
        // 5^38 = 363797880709171295166015625 (27 digits -> 11 leading fractional zeros)
        let exact_2_neg_38 = dec("0.00000000000363797880709171295166015625");
        let f_2_neg_38 = 2.0_f64.powi(-38);
        assert_eq!(cmp_decimal_float(exact_2_neg_38, f_2_neg_38), Some(Ordering::Equal));
        assert_eq!(
            cmp_decimal_float(exact_2_neg_38, f64::from_bits(f_2_neg_38.to_bits() + 1)),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp_decimal_float(exact_2_neg_38, f64::from_bits(f_2_neg_38.to_bits() - 1)),
            Some(Ordering::Greater)
        );

        // Above 2^53 precision boundary and negative mirror
        assert_eq!(
            cmp_decimal_float(dec("9007199254740993.0"), (1u64 << 53) as f64),
            Some(Ordering::Greater)
        );
        assert_eq!(
            cmp_decimal_float(dec("-9007199254740993.0"), -((1u64 << 53) as f64)),
            Some(Ordering::Less)
        );
        assert_eq!(cmp_decimal_float(dec("0.500"), 0.5), Some(Ordering::Equal));
        assert_eq!(cmp_decimal_float(dec("0.25"), 0.25), Some(Ordering::Equal));
    }
}
