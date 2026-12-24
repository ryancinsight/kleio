//! Fixed-scale exact Decimal index keys for lexicographic byte providers.
//! This codec does not register or enable any SQL secondary index.
use crate::core::common::types::{Decimal, DecimalType};
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecimalIndexComparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Inclusive key range. Byte order is numeric order within one descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecimalIndexRange {
    pub first: [u8; 16],
    pub last: [u8; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecimalIndexKeyCodec {
    spec: DecimalType,
}

impl DecimalIndexKeyCodec {
    pub const fn new(spec: DecimalType) -> Self {
        Self { spec }
    }

    const fn coefficient_key(coefficient: i128) -> [u8; 16] {
        // Reverse two's-complement sign ordering, then use lexicographic BE.
        ((coefficient as u128) ^ (1_u128 << 127)).to_be_bytes()
    }

    /// Store canonical declared-scale values only. SQL NULL is not in the
    /// ordinary comparison index; enforce NULL/uniqueness separately.
    pub fn encode(
        self,
        value: Option<Decimal>,
    ) -> Result<Option<[u8; 16]>, crate::core::common::types::DecimalError> {
        value
            .map(|value| {
                self.spec.validate(value)?;
                Ok(Self::coefficient_key(value.coefficient()))
            })
            .transpose()
    }

    /// Decode only a complete key within the declared precision.
    pub fn decode(self, key: &[u8]) -> Result<Decimal, crate::core::common::OxidbError> {
        use crate::core::common::OxidbError;
        let bytes: [u8; 16] = key
            .try_into()
            .map_err(|_| OxidbError::Index("Decimal index key must be exactly 16 bytes".into()))?;
        let coefficient = (u128::from_be_bytes(bytes) ^ (1_u128 << 127)) as i128;
        let value = Decimal::from_coefficient(coefficient, self.spec.scale())
            .map_err(|error| OxidbError::Index(error.to_string()))?;
        self.spec.validate(value).map_err(|error| OxidbError::Index(error.to_string()))?;
        Ok(value)
    }

    /// At most two disjoint inclusive ranges, in numeric order. A NULL
    /// ordinary comparison threshold returns no range (UNKNOWN). No rounding
    /// of stored values or binary floating-point conversion occurs.
    pub fn ranges(
        self,
        comparison: DecimalIndexComparison,
        threshold: Option<Decimal>,
    ) -> Result<[Option<DecimalIndexRange>; 2], crate::core::common::types::DecimalError> {
        use DecimalIndexComparison::*;
        let Some(threshold) = threshold else {
            return Ok([None, None]);
        };
        let max = 10_i128.pow(u32::from(self.spec.precision())) - 1;
        let min = -max;
        let range = |first: i128, last: i128| {
            let (first, last) = (first.max(min), last.min(max));
            (first <= last).then(|| DecimalIndexRange {
                first: Self::coefficient_key(first),
                last: Self::coefficient_key(last),
            })
        };
        let lower = Decimal::from_coefficient(min, self.spec.scale())?;
        let upper = Decimal::from_coefficient(max, self.spec.scale())?;
        if threshold < lower {
            return Ok([
                match comparison {
                    Ne | Gt | Ge => range(min, max),
                    _ => None,
                },
                None,
            ]);
        }
        if threshold > upper {
            return Ok([
                match comparison {
                    Ne | Lt | Le => range(min, max),
                    _ => None,
                },
                None,
            ]);
        }
        // Within the representable interval, scaling up cannot exceed the
        // declared coefficient bound. Scaling down uses Euclidean floor, not
        // truncation toward zero, which is essential for negative thresholds.
        let (floor, exact) = match threshold.scale().cmp(&self.spec.scale()) {
            Ordering::Equal => (threshold.coefficient(), true),
            Ordering::Less => {
                let multiplier = 10_i128.pow(u32::from(self.spec.scale() - threshold.scale()));
                (
                    threshold
                        .coefficient()
                        .checked_mul(multiplier)
                        .ok_or(crate::core::common::types::DecimalError::Overflow)?,
                    true,
                )
            }
            Ordering::Greater => {
                let divisor = 10_i128.pow(u32::from(threshold.scale() - self.spec.scale()));
                (
                    threshold.coefficient().div_euclid(divisor),
                    threshold.coefficient().rem_euclid(divisor) == 0,
                )
            }
        };
        // Every bounded coefficient has magnitude <= 10^38 - 1, so ±1 fits
        // in i128 even when outside the declared domain (range clips it).
        Ok(match comparison {
            Eq if exact => [range(floor, floor), None],
            Eq => [None, None],
            Ne if exact => [range(min, floor - 1), range(floor + 1, max)],
            Ne => [range(min, max), None],
            Lt => [range(min, floor - i128::from(exact)), None],
            Le => [range(min, floor), None],
            Gt => [range(floor + 1, max), None],
            Ge => [range(floor + i128::from(!exact), max), None],
        })
    }
}
