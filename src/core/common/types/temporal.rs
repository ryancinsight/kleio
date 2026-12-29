//! Canonical SQL temporal primitives (`DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL`).
//!
//! Pure-Rust implementation with strict Gregorian validation (proleptic years
//! `0001..=9999`), canonical ISO-8601 formatting, and total ordering.

use serde::{Deserialize, Serialize};
use std::fmt;

const MICROS_PER_SEC: i64 = 1_000_000;
const MICROS_PER_MIN: i64 = 60 * MICROS_PER_SEC;
const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MIN;
const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;

/// Gregorian calendar date stored as days since `1970-01-01`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SqlDate(i32);

/// Time of day stored as microseconds since `00:00:00`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SqlTime(i64);

/// Naive timestamp (without timezone) stored as microseconds since `1970-01-01T00:00:00`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SqlTimestamp(i64);

/// UTC-normalized timestamp (`TIMESTAMPTZ`) stored as UTC microseconds since Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SqlTimestampTz(i64);

/// SQL interval storing calendar months, days, and microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SqlInterval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

impl Ord for SqlInterval {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let to_key = |v: &Self| -> i128 {
            i128::from(v.months) * 30 * i128::from(MICROS_PER_DAY)
                + i128::from(v.days) * i128::from(MICROS_PER_DAY)
                + i128::from(v.micros)
        };
        to_key(self)
            .cmp(&to_key(other))
            .then_with(|| self.months.cmp(&other.months))
            .then_with(|| self.days.cmp(&other.days))
            .then_with(|| self.micros.cmp(&other.micros))
    }
}

impl PartialOrd for SqlInterval {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant civil-to-days conversion (days since `1970-01-01`).
fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i32> {
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let dim = days_in_month(year, month);
    if day == 0 || day > dim {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    i32::try_from(era * 146_097 + doe - 719_468).ok()
}

/// Howard Hinnant days-to-civil conversion.
fn civil_from_days(days: i32) -> (i32, u32, u32) {
    let z = i64::from(days) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year as i32, m as u32, d as u32)
}

fn parse_exact_digits(bytes: &[u8], count: usize) -> Option<u32> {
    if bytes.len() != count || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn parse_fraction_micros(frac: &str) -> Result<i64, String> {
    if frac.is_empty() || frac.len() > 6 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid fractional seconds '.{frac}'"));
    }
    let mut padded = frac.to_owned();
    while padded.len() < 6 {
        padded.push('0');
    }
    padded.parse::<i64>().map_err(|_| format!("Invalid fractional seconds '.{frac}'"))
}

fn format_micros(f: &mut fmt::Formatter<'_>, micros: i64) -> fmt::Result {
    let h = micros / MICROS_PER_HOUR;
    let rem = micros % MICROS_PER_HOUR;
    let m = rem / MICROS_PER_MIN;
    let rem = rem % MICROS_PER_MIN;
    let s = rem / MICROS_PER_SEC;
    let us = rem % MICROS_PER_SEC;
    if us == 0 {
        write!(f, "{h:02}:{m:02}:{s:02}")
    } else {
        let mut frac = format!("{us:06}");
        while frac.ends_with('0') {
            frac.pop();
        }
        write!(f, "{h:02}:{m:02}:{s:02}.{frac}")
    }
}

impl SqlDate {
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let b = trimmed.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return Err(format!("Invalid DATE literal '{text}'; expected YYYY-MM-DD"));
        }
        let year = parse_exact_digits(&b[0..4], 4)
            .ok_or_else(|| format!("Invalid year in DATE '{text}'"))? as i32;
        let month = parse_exact_digits(&b[5..7], 2)
            .ok_or_else(|| format!("Invalid month in DATE '{text}'"))?;
        let day = parse_exact_digits(&b[8..10], 2)
            .ok_or_else(|| format!("Invalid day in DATE '{text}'"))?;
        days_from_civil(year, month, day)
            .map(Self)
            .ok_or_else(|| format!("Out-of-range DATE '{text}'"))
    }

    #[must_use]
    pub const fn days_since_epoch(self) -> i32 {
        self.0
    }
}

impl fmt::Display for SqlDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = civil_from_days(self.0);
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

impl SqlTime {
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let (hms, frac) = match trimmed.split_once('.') {
            Some((left, right)) => (left, Some(right)),
            None => (trimmed, None),
        };
        let b = hms.as_bytes();
        if b.len() != 8 || b[2] != b':' || b[5] != b':' {
            return Err(format!("Invalid TIME literal '{text}'; expected HH:MM:SS[.ffffff]"));
        }
        let h =
            parse_exact_digits(&b[0..2], 2).ok_or_else(|| format!("Invalid hour in '{text}'"))?;
        let m =
            parse_exact_digits(&b[3..5], 2).ok_or_else(|| format!("Invalid minute in '{text}'"))?;
        let s =
            parse_exact_digits(&b[6..8], 2).ok_or_else(|| format!("Invalid second in '{text}'"))?;
        if h > 23 || m > 59 || s > 59 {
            return Err(format!("Out-of-range TIME '{text}'"));
        }
        let us = match frac {
            Some(f) => parse_fraction_micros(f)?,
            None => 0,
        };
        Ok(Self(
            i64::from(h) * MICROS_PER_HOUR
                + i64::from(m) * MICROS_PER_MIN
                + i64::from(s) * MICROS_PER_SEC
                + us,
        ))
    }

    #[must_use]
    pub const fn micros_since_midnight(self) -> i64 {
        self.0
    }
}

impl fmt::Display for SqlTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_micros(f, self.0)
    }
}

fn split_datetime(text: &str) -> Result<(&str, &str), String> {
    if let Some(pos) = text.find(['T', 't', ' ']) {
        Ok((&text[..pos], &text[pos + 1..]))
    } else {
        Err(format!("Invalid TIMESTAMP literal '{text}'"))
    }
}

impl SqlTimestamp {
    pub(crate) fn checked_micros(us: i128) -> Option<Self> {
        let us = i64::try_from(us).ok()?;
        let days = i32::try_from(us.div_euclid(MICROS_PER_DAY)).ok()?;
        let year = civil_from_days(days).0;
        (1..=9999).contains(&year).then_some(Self(us))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let (date_str, time_str) = split_datetime(trimmed)?;
        let date = SqlDate::parse(date_str)?;
        let time = SqlTime::parse(time_str)?;
        let micros = i64::from(date.0)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|d| d.checked_add(time.0))
            .ok_or_else(|| format!("TIMESTAMP overflow for '{text}'"))?;
        Ok(Self(micros))
    }

    #[must_use]
    pub const fn micros_since_epoch(self) -> i64 {
        self.0
    }
}

impl fmt::Display for SqlTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = self.0.div_euclid(MICROS_PER_DAY) as i32;
        let time = self.0.rem_euclid(MICROS_PER_DAY);
        write!(f, "{}T", SqlDate(days))?;
        format_micros(f, time)
    }
}

fn parse_tz_offset_micros(offset: &str) -> Result<i64, String> {
    if offset.eq_ignore_ascii_case("Z") {
        return Ok(0);
    }
    let (sign, rest) = if let Some(r) = offset.strip_prefix('+') {
        (1i64, r)
    } else if let Some(r) = offset.strip_prefix('-') {
        (-1i64, r)
    } else {
        return Err(format!("Invalid timezone offset '{offset}'"));
    };
    let (h, m) = if let Some((hs, ms)) = rest.split_once(':') {
        let h = parse_exact_digits(hs.as_bytes(), 2)
            .ok_or_else(|| format!("Invalid offset hour in '{offset}'"))?;
        let m = parse_exact_digits(ms.as_bytes(), 2)
            .ok_or_else(|| format!("Invalid offset minute in '{offset}'"))?;
        (h, m)
    } else if rest.len() == 2 {
        (
            parse_exact_digits(rest.as_bytes(), 2)
                .ok_or_else(|| format!("Invalid offset hour in '{offset}'"))?,
            0,
        )
    } else {
        return Err(format!("Invalid timezone offset '{offset}'"));
    };
    if h > 23 || m > 59 {
        return Err(format!("Out-of-range timezone offset '{offset}'"));
    }
    Ok(sign * (i64::from(h) * MICROS_PER_HOUR + i64::from(m) * MICROS_PER_MIN))
}

impl SqlTimestampTz {
    pub(crate) fn checked_utc(us: i128) -> Option<Self> {
        SqlTimestamp::checked_micros(us).map(|t| Self(t.0))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let (date_str, rest) = split_datetime(trimmed)?;
        let date = SqlDate::parse(date_str)?;
        let (time_str, offset_str) = if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
            (stripped, "Z")
        } else if let Some(idx) = rest.rfind(['+', '-']) {
            (&rest[..idx], &rest[idx..])
        } else {
            (rest, "Z")
        };
        let time = SqlTime::parse(time_str)?;
        let offset = parse_tz_offset_micros(offset_str)?;
        let utc = i64::from(date.0)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|d| d.checked_add(time.0))
            .and_then(|v| v.checked_sub(offset))
            .ok_or_else(|| format!("TIMESTAMPTZ overflow for '{text}'"))?;
        Ok(Self(utc))
    }

    #[must_use]
    pub const fn utc_micros(self) -> i64 {
        self.0
    }
}

impl fmt::Display for SqlTimestampTz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}Z", SqlTimestamp(self.0))
    }
}

impl SqlInterval {
    /// Apply calendar months before days and elapsed microseconds, clipping the
    /// day to the destination month. Zoned timestamps use Kleio's UTC timeline.
    pub(crate) fn shift_micros(self, instant: i64, add: bool) -> Option<i128> {
        let sign = if add { 1_i64 } else { -1 };
        let mut days = instant.div_euclid(MICROS_PER_DAY);
        if self.months != 0 {
            let (year, month, day) = civil_from_days(i32::try_from(days).ok()?);
            let index = i64::from(year) * 12 + i64::from(month) - 1 + sign * i64::from(self.months);
            let y = i32::try_from(index.div_euclid(12)).ok()?;
            let m = index.rem_euclid(12) as u32 + 1;
            days = i64::from(days_from_civil(y, m, day.min(days_in_month(y, m)))?);
        }
        days += sign * i64::from(self.days);
        Some(
            i128::from(days) * i128::from(MICROS_PER_DAY)
                + i128::from(instant.rem_euclid(MICROS_PER_DAY))
                + i128::from(sign) * i128::from(self.micros),
        )
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("Empty INTERVAL literal".into());
        }
        let mut months: i32 = 0;
        let mut days: i32 = 0;
        let mut micros: i64 = 0;
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let mut idx = 0usize;
        while idx < tokens.len() {
            if tokens[idx].contains(':') {
                let (sign, unsigned) = if let Some(r) = tokens[idx].strip_prefix('-') {
                    (-1i64, r)
                } else {
                    (1i64, tokens[idx])
                };
                let time = SqlTime::parse(unsigned)?;
                micros = micros
                    .checked_add(sign * time.0)
                    .ok_or_else(|| format!("INTERVAL overflow for '{text}'"))?;
                idx += 1;
                continue;
            }
            let num: i64 =
                tokens[idx].parse().map_err(|_| format!("Invalid INTERVAL value '{text}'"))?;
            idx += 1;
            let unit = tokens
                .get(idx)
                .ok_or_else(|| format!("Missing INTERVAL unit in '{text}'"))?
                .to_ascii_lowercase();
            idx += 1;
            match unit.as_str() {
                "year" | "years" => {
                    months = months
                        .checked_add(
                            i32::try_from(num.checked_mul(12).ok_or("INTERVAL overflow")?)
                                .map_err(|_| "INTERVAL overflow")?,
                        )
                        .ok_or("INTERVAL overflow")?;
                }
                "month" | "months" => {
                    months = months
                        .checked_add(i32::try_from(num).map_err(|_| "INTERVAL overflow")?)
                        .ok_or("INTERVAL overflow")?;
                }
                "week" | "weeks" => {
                    days = days
                        .checked_add(
                            i32::try_from(num.checked_mul(7).ok_or("INTERVAL overflow")?)
                                .map_err(|_| "INTERVAL overflow")?,
                        )
                        .ok_or("INTERVAL overflow")?;
                }
                "day" | "days" => {
                    days = days
                        .checked_add(i32::try_from(num).map_err(|_| "INTERVAL overflow")?)
                        .ok_or("INTERVAL overflow")?;
                }
                "hour" | "hours" => {
                    micros = micros
                        .checked_add(num.checked_mul(MICROS_PER_HOUR).ok_or("INTERVAL overflow")?)
                        .ok_or("INTERVAL overflow")?;
                }
                "minute" | "minutes" | "min" | "mins" => {
                    micros = micros
                        .checked_add(num.checked_mul(MICROS_PER_MIN).ok_or("INTERVAL overflow")?)
                        .ok_or("INTERVAL overflow")?;
                }
                "second" | "seconds" | "sec" | "secs" => {
                    micros = micros
                        .checked_add(num.checked_mul(MICROS_PER_SEC).ok_or("INTERVAL overflow")?)
                        .ok_or("INTERVAL overflow")?;
                }
                _ => return Err(format!("Unsupported INTERVAL unit '{unit}'")),
            }
        }
        Ok(Self { months, days, micros })
    }
}

impl fmt::Display for SqlInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if self.months != 0 {
            parts.push(format!("{} mons", self.months));
        }
        if self.days != 0 {
            parts.push(format!("{} days", self.days));
        }
        if self.micros != 0 || parts.is_empty() {
            let sign = if self.micros < 0 { "-" } else { "" };
            let abs = self.micros.abs();
            let h = abs / MICROS_PER_HOUR;
            let m = (abs % MICROS_PER_HOUR) / MICROS_PER_MIN;
            let s = (abs % MICROS_PER_MIN) / MICROS_PER_SEC;
            let us = abs % MICROS_PER_SEC;
            if us == 0 {
                parts.push(format!("{sign}{h:02}:{m:02}:{s:02}"));
            } else {
                parts.push(format!("{sign}{h:02}:{m:02}:{s:02}.{us:06}"));
            }
        }
        write!(f, "{}", parts.join(" "))
    }
}
