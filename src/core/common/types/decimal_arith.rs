//! Exact checked arithmetic for [`Decimal`] values without binary floating point.

use super::decimal::{Decimal, DecimalError, MAX_DECIMAL_PRECISION};

fn pow10_factor(exp: u8) -> Result<i128, DecimalError> {
    10_i128.checked_pow(u32::from(exp)).ok_or(DecimalError::Overflow)
}

fn align_scales(a: Decimal, b: Decimal) -> Result<(i128, i128, u8), DecimalError> {
    let target = a.scale().max(b.scale());
    let ca = if target > a.scale() {
        a.coefficient()
            .checked_mul(pow10_factor(target - a.scale())?)
            .ok_or(DecimalError::Overflow)?
    } else {
        a.coefficient()
    };
    let cb = if target > b.scale() {
        b.coefficient()
            .checked_mul(pow10_factor(target - b.scale())?)
            .ok_or(DecimalError::Overflow)?
    } else {
        b.coefficient()
    };
    Ok((ca, cb, target))
}

impl Decimal {
    /// Exact checked addition preserving `max(self.scale(), other.scale())`.
    pub fn checked_add(self, other: Self) -> Result<Self, DecimalError> {
        let (ca, cb, scale) = align_scales(self, other)?;
        let sum = ca.checked_add(cb).ok_or(DecimalError::Overflow)?;
        Self::from_coefficient(sum, scale)
    }

    /// Exact checked subtraction preserving `max(self.scale(), other.scale())`.
    pub fn checked_sub(self, other: Self) -> Result<Self, DecimalError> {
        let (ca, cb, scale) = align_scales(self, other)?;
        let diff = ca.checked_sub(cb).ok_or(DecimalError::Overflow)?;
        Self::from_coefficient(diff, scale)
    }

    /// Exact checked multiplication with scale `self.scale() + other.scale()`.
    pub fn checked_mul(self, other: Self) -> Result<Self, DecimalError> {
        let scale = self.scale().checked_add(other.scale()).ok_or(DecimalError::Overflow)?;
        if scale > MAX_DECIMAL_PRECISION {
            return Err(DecimalError::InvalidScale);
        }
        let prod =
            self.coefficient().checked_mul(other.coefficient()).ok_or(DecimalError::Overflow)?;
        Self::from_coefficient(prod, scale)
    }

    /// Checked decimal division returning a result at `target_scale` using
    /// half-away-from-zero rounding. Rejects division by zero.
    pub fn checked_div_scaled(self, other: Self, target_scale: u8) -> Result<Self, DecimalError> {
        if other.coefficient() == 0 {
            return Err(DecimalError::InvalidLiteral);
        }
        if target_scale > MAX_DECIMAL_PRECISION {
            return Err(DecimalError::InvalidScale);
        }
        let (ca, cb, _) = align_scales(self, other)?;
        let factor = pow10_factor(target_scale)?;
        let numer = ca.checked_mul(factor).ok_or(DecimalError::Overflow)?;
        let quot = numer.checked_div(cb).ok_or(DecimalError::Overflow)?;
        let rem = numer.checked_rem(cb).ok_or(DecimalError::Overflow)?;
        let round_up = rem.unsigned_abs().saturating_mul(2) >= cb.unsigned_abs();
        let rounded = if round_up {
            let step = if (numer >= 0) == (cb >= 0) { 1 } else { -1 };
            quot.checked_add(step).ok_or(DecimalError::Overflow)?
        } else {
            quot
        };
        Self::from_coefficient(rounded, target_scale)
    }

    /// Checked remainder preserving `max(self.scale(), other.scale())`.
    pub fn checked_rem(self, other: Self) -> Result<Self, DecimalError> {
        if other.coefficient() == 0 {
            return Err(DecimalError::InvalidLiteral);
        }
        let (ca, cb, scale) = align_scales(self, other)?;
        let rem = ca.checked_rem(cb).ok_or(DecimalError::Overflow)?;
        Self::from_coefficient(rem, scale)
    }

    /// Checked negation preserving scale.
    pub fn checked_neg(self) -> Result<Self, DecimalError> {
        let neg = self.coefficient().checked_neg().ok_or(DecimalError::Overflow)?;
        Self::from_coefficient(neg, self.scale())
    }

    /// Checked absolute value preserving scale.
    pub fn checked_abs(self) -> Result<Self, DecimalError> {
        let abs = self.coefficient().checked_abs().ok_or(DecimalError::Overflow)?;
        Self::from_coefficient(abs, self.scale())
    }

    /// Round to `target_scale` decimal places using half-away-from-zero.
    pub fn round_scaled(self, target_scale: u8) -> Result<Self, DecimalError> {
        if target_scale >= self.scale() {
            let extra = target_scale - self.scale();
            let coeff = self
                .coefficient()
                .checked_mul(pow10_factor(extra)?)
                .ok_or(DecimalError::Overflow)?;
            return Self::from_coefficient(coeff, target_scale);
        }
        let divisor = pow10_factor(self.scale() - target_scale)?;
        let quot = self.coefficient() / divisor;
        let rem = self.coefficient() % divisor;
        let round_up = rem.unsigned_abs().saturating_mul(2) >= divisor.unsigned_abs();
        let rounded =
            if round_up { quot + if self.coefficient() >= 0 { 1 } else { -1 } } else { quot };
        Self::from_coefficient(rounded, target_scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        Decimal::parse_literal(s).expect("valid decimal")
    }

    #[test]
    fn exact_decimal_arithmetic_and_rounding() {
        assert_eq!(dec("1.25").checked_add(dec("2.5")).expect("add"), dec("3.75"));
        assert_eq!(dec("10.00").checked_sub(dec("3.75")).expect("sub"), dec("6.25"));
        assert_eq!(dec("1.50").checked_mul(dec("2.0")).expect("mul"), dec("3.000"));
        assert_eq!(dec("10").checked_div_scaled(dec("3"), 4).expect("div"), dec("3.3333"));
        assert_eq!(dec("10").checked_div_scaled(dec("4"), 2).expect("div2"), dec("2.50"));
        assert_eq!(dec("10.50").checked_rem(dec("3.00")).expect("rem"), dec("1.50"));
        assert_eq!(dec("-1.25").checked_neg().expect("neg"), dec("1.25"));
        assert_eq!(dec("-1.25").checked_abs().expect("abs"), dec("1.25"));
        assert_eq!(dec("1.235").round_scaled(2).expect("round"), dec("1.24"));
        assert_eq!(dec("-1.235").round_scaled(2).expect("round neg"), dec("-1.24"));
        assert!(matches!(
            dec("1").checked_div_scaled(dec("0"), 2),
            Err(DecimalError::InvalidLiteral)
        ));
    }
}
