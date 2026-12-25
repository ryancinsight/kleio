//! Exact, bounded decimal values for the SQL migration profile.
//! The catalog type and value are separate: values retain their scale while
//! numeric equality and ordering ignore insignificant trailing zeroes.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU8;

/// All signed coefficients with 38 decimal digits fit in i128.
pub const MAX_DECIMAL_PRECISION: u8 = 38;
const MAX_LITERAL_BYTES: usize = 41; // sign, integer zero, point, 38 digits

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecimalError {
    InvalidPrecision,
    InvalidScale,
    InvalidLiteral,
    Overflow,
    ScaleMismatch,
    InexactRescale,
    NonCanonicalCoefficient,
    BatchLengthMismatch,
    BatchTooLarge,
}

impl fmt::Display for DecimalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPrecision => "decimal precision is outside 1..=38",
            Self::InvalidScale => "decimal scale is outside its supported precision",
            Self::InvalidLiteral => "invalid bounded decimal literal",
            Self::Overflow => "decimal coefficient exceeds declared precision",
            Self::ScaleMismatch => "decimal literal scale differs from declared scale",
            Self::InexactRescale => "decimal rescaling would discard nonzero digits",
            Self::NonCanonicalCoefficient => "decimal coefficient is not canonical integer text",
            Self::BatchLengthMismatch => "decimal input and scratch batch lengths differ",
            Self::BatchTooLarge => "decimal preflight batch exceeds 1024 rows",
        })
    }
}

impl std::error::Error for DecimalError {}

/// Version-one schema descriptor. Precision and scale are checked at every
/// constructor and deserialization boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "DecimalTypeWire", into = "DecimalTypeWire")]
pub struct DecimalType {
    precision: u8,
    scale: u8,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecimalTypeWire {
    precision: u8,
    scale: u8,
}

impl TryFrom<DecimalTypeWire> for DecimalType {
    type Error = DecimalError;
    fn try_from(wire: DecimalTypeWire) -> Result<Self, Self::Error> {
        Self::new(wire.precision, wire.scale)
    }
}

impl From<DecimalType> for DecimalTypeWire {
    fn from(value: DecimalType) -> Self {
        Self { precision: value.precision, scale: value.scale }
    }
}

impl DecimalType {
    pub const fn new(precision: u8, scale: u8) -> Result<Self, DecimalError> {
        if precision == 0 || precision > MAX_DECIMAL_PRECISION {
            return Err(DecimalError::InvalidPrecision);
        }
        if scale > precision {
            return Err(DecimalError::InvalidScale);
        }
        Ok(Self { precision, scale })
    }

    pub const fn precision(self) -> u8 {
        self.precision
    }
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Require a source literal at exactly the declared scale. This is the
    /// deterministic transport preflight, with no implicit rounding.
    pub fn parse_exact(self, text: &str) -> Result<Decimal, DecimalError> {
        let value = Decimal::parse_literal(text)?;
        self.validate(value)?;
        Ok(value)
    }

    /// Explicit exact rescaling; padding zeroes or dropping only trailing
    /// zeroes is allowed. Any nonzero discarded digit is rejected.
    pub fn parse_rescaled_exact(self, text: &str) -> Result<Decimal, DecimalError> {
        self.rescale_exact(Decimal::parse_literal(text)?)
    }

    /// Validate a bounded nullable transport batch before changing the caller's
    /// typed scratch. No database or destination writer is opened here.
    /// Two passes avoid temporary allocation; at most 1024 cells are accepted.
    pub fn preflight_exact_into(
        self,
        source: &[Option<&str>],
        scratch: &mut [Option<Decimal>],
    ) -> Result<(), DecimalError> {
        if source.len() != scratch.len() {
            return Err(DecimalError::BatchLengthMismatch);
        }
        if source.len() > 1024 {
            return Err(DecimalError::BatchTooLarge);
        }
        for text in source.iter().flatten() {
            self.parse_exact(text)?;
        }
        // Immutable input and pure parsing mean no new error can arise after
        // successful preflight.
        for (src, dst) in source.iter().zip(scratch) {
            *dst = src.map(|text| self.parse_exact(text)).transpose()?;
        }
        Ok(())
    }
    pub fn validate(self, value: Decimal) -> Result<(), DecimalError> {
        if value.scale() != self.scale {
            return Err(DecimalError::ScaleMismatch);
        }
        if value.coefficient.unsigned_abs() >= ten_pow(self.precision) {
            return Err(DecimalError::Overflow);
        }
        Ok(())
    }

    pub fn rescale_exact(self, value: Decimal) -> Result<Decimal, DecimalError> {
        let coefficient = match self.scale.cmp(&value.scale()) {
            Ordering::Equal => value.coefficient,
            Ordering::Greater => value
                .coefficient
                .checked_mul(ten_pow(self.scale - value.scale()) as i128)
                .ok_or(DecimalError::Overflow)?,
            Ordering::Less => {
                let divisor = ten_pow(value.scale() - self.scale) as i128;
                if value.coefficient % divisor != 0 {
                    return Err(DecimalError::InexactRescale);
                }
                value.coefficient / divisor
            }
        };
        let result = Decimal::from_coefficient(coefficient, self.scale)?;
        self.validate(result)?;
        Ok(result)
    }
}

/// A signed integer coefficient multiplied by 10^-scale. This is a new
/// value type, not an alias or representation change to legacy Value/DataType.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "DecimalWire", into = "DecimalWire")]
pub struct Decimal {
    coefficient: i128,
    scale_plus_one: NonZeroU8,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecimalWire {
    // Strings prevent JSON binary64 consumers rounding large coefficients.
    coefficient: String,
    scale: u8,
}

impl TryFrom<DecimalWire> for Decimal {
    type Error = DecimalError;
    fn try_from(wire: DecimalWire) -> Result<Self, Self::Error> {
        if wire.coefficient.len() > 39 {
            return Err(DecimalError::NonCanonicalCoefficient);
        }
        let coefficient =
            wire.coefficient.parse::<i128>().map_err(|_| DecimalError::NonCanonicalCoefficient)?;
        if coefficient.to_string() != wire.coefficient {
            return Err(DecimalError::NonCanonicalCoefficient);
        }
        Self::from_coefficient(coefficient, wire.scale)
    }
}

impl From<Decimal> for DecimalWire {
    fn from(value: Decimal) -> Self {
        Self { coefficient: value.coefficient.to_string(), scale: value.scale() }
    }
}

fn ten_pow(exp: u8) -> u128 {
    // Every exponent in this module is bounded by MAX_DECIMAL_PRECISION.
    10_u128.pow(u32::from(exp))
}

impl Decimal {
    pub fn from_coefficient(coefficient: i128, scale: u8) -> Result<Self, DecimalError> {
        if scale > MAX_DECIMAL_PRECISION {
            return Err(DecimalError::InvalidScale);
        }
        if coefficient.unsigned_abs() >= ten_pow(MAX_DECIMAL_PRECISION) {
            return Err(DecimalError::Overflow);
        }
        Ok(Self {
            coefficient,
            scale_plus_one: NonZeroU8::new(scale + 1).ok_or(DecimalError::InvalidScale)?,
        })
    }

    /// Value-level inferred descriptor; declared precision belongs to the catalog.
    pub const fn inferred_type(self) -> DecimalType {
        DecimalType { precision: MAX_DECIMAL_PRECISION, scale: self.scale() }
    }

    pub const fn coefficient(self) -> i128 {
        self.coefficient
    }
    pub const fn scale(self) -> u8 {
        self.scale_plus_one.get() - 1
    }

    /// Restricted fixed-point ASCII decimal grammar: optional sign, optional
    /// integer digits, optional point followed by fractional digits (requiring
    /// at least one digit overall, and at least one fractional digit after a
    /// point). Exponents, whitespace, Unicode digits and unbounded literals
    /// are deliberately unsupported.
    pub fn parse_literal(text: &str) -> Result<Self, DecimalError> {
        if text.is_empty() || text.len() > MAX_LITERAL_BYTES {
            return Err(DecimalError::InvalidLiteral);
        }
        let bytes = text.as_bytes();
        let (negative, digits) = match bytes[0] {
            b'-' => (true, &bytes[1..]),
            b'+' => (false, &bytes[1..]),
            _ => (false, bytes),
        };
        let mut coefficient = 0_i128;
        let mut scale = 0_u8;
        let mut integer_digits = 0_u8;
        let mut point = false;
        for byte in digits {
            match byte {
                b'.' if !point => point = true,
                b'0'..=b'9' => {
                    coefficient = coefficient
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(i128::from(byte - b'0')))
                        .ok_or(DecimalError::Overflow)?;
                    if point {
                        scale += 1;
                        if scale > MAX_DECIMAL_PRECISION {
                            return Err(DecimalError::InvalidScale);
                        }
                    } else {
                        integer_digits += 1;
                    }
                }
                _ => return Err(DecimalError::InvalidLiteral),
            }
        }
        if (point && scale == 0) || (!point && integer_digits == 0) {
            return Err(DecimalError::InvalidLiteral);
        }
        Self::from_coefficient(if negative { -coefficient } else { coefficient }, scale)
    }

    fn normalized(self) -> (i128, u8) {
        let (mut coefficient, mut scale) = (self.coefficient, self.scale());
        while scale != 0 && coefficient % 10 == 0 {
            coefficient /= 10;
            scale -= 1;
        }
        (coefficient, scale)
    }

    fn magnitude_cmp(self, other: Self) -> Ordering {
        let (a, b) = (self.coefficient.unsigned_abs(), other.coefficient.unsigned_abs());
        match self.scale().cmp(&other.scale()) {
            Ordering::Equal => a.cmp(&b),
            Ordering::Less => other.magnitude_cmp(self).reverse(),
            Ordering::Greater => {
                // Divide instead of multiplying a large coefficient into an
                // overflowing common scale. Remainder resolves exact ties.
                let divisor = ten_pow(self.scale() - other.scale());
                (a / divisor).cmp(&b).then_with(|| (a % divisor).cmp(&0))
            }
        }
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Decimal {}
impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.coefficient.signum().cmp(&other.coefficient.signum()).then_with(|| {
            let magnitude = self.magnitude_cmp(*other);
            if self.coefficient < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        })
    }
}
impl Hash for Decimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.normalized().hash(state);
    }
}
impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.coefficient < 0 {
            f.write_str("-")?;
        }
        let magnitude = self.coefficient.unsigned_abs();
        if self.scale() == 0 {
            return write!(f, "{magnitude}");
        }
        let divisor = ten_pow(self.scale());
        let (whole, fraction) = (magnitude / divisor, magnitude % divisor);
        write!(f, "{whole}.{fraction:0width$}", width = usize::from(self.scale()))
    }
}
