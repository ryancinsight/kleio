//! SQL window frame grammar. Resolve offsets once per call, even for empty input.

use super::ast::{NullsOrder, OrderItem, ScalarExpr};
use super::eval::{eval_expr, EvalCtx};
use super::expr_parser::Cursor;
use crate::core::common::OxidbError;
use crate::core::types::DataType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unit {
    Rows,
    Range,
    Groups,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exclude {
    None,
    Current,
    Group,
    Ties,
}

#[derive(Clone, Debug)]
pub(super) enum Bound<T> {
    First,
    Before(T),
    Current,
    After(T),
    Last,
}

impl<T> Bound<T> {
    // SQL prohibits reversed categories, but 1 PRECEDING to 2 PRECEDING is legal and empty.
    fn category(&self) -> u8 {
        match self {
            Self::First => 0,
            Self::Before(_) => 1,
            Self::Current => 2,
            Self::After(_) => 3,
            Self::Last => 4,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Frame<T> {
    pub(super) unit: Unit,
    pub(super) start: Bound<T>,
    pub(super) end: Bound<T>,
    pub(super) exclude: Exclude,
    pub(super) descending: bool,
    pub(super) nulls: Option<NullsOrder>,
}

impl Default for Frame<DataType> {
    fn default() -> Self {
        Self {
            unit: Unit::Range,
            start: Bound::First,
            end: Bound::Current,
            exclude: Exclude::None,
            descending: false,
            nulls: None,
        }
    }
}

impl Cursor<'_> {
    pub(super) fn parse_frame(
        &mut self,
        order: &[OrderItem],
    ) -> Result<Option<Box<Frame<ScalarExpr>>>, OxidbError> {
        let unit = if self.eat_kw("ROWS") {
            Unit::Rows
        } else if self.eat_kw("RANGE") {
            Unit::Range
        } else if self.eat_kw("GROUPS") {
            if order.is_empty() {
                return Err(OxidbError::SqlParsing("GROUPS requires ORDER BY".into()));
            }
            Unit::Groups
        } else {
            return Ok(None);
        };
        let between = self.eat_kw("BETWEEN");
        let start = self.parse_frame_bound()?;
        let end = if between {
            self.expect_kw("AND")?;
            self.parse_frame_bound()?
        } else {
            Bound::Current
        };
        if matches!(start, Bound::Last)
            || matches!(end, Bound::First)
            || start.category() > end.category()
        {
            return Err(OxidbError::SqlParsing("Invalid window frame bounds".into()));
        }
        if unit == Unit::Range
            && order.len() != 1
            && [&start, &end].iter().any(|b| matches!(b, Bound::Before(_) | Bound::After(_)))
        {
            return Err(OxidbError::SqlParsing(
                "RANGE with an offset requires exactly one ORDER BY key".into(),
            ));
        }
        let exclude = if !self.eat_kw("EXCLUDE") {
            Exclude::None
        } else if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            Exclude::Current
        } else if self.eat_kw("GROUP") {
            Exclude::Group
        } else if self.eat_kw("TIES") {
            Exclude::Ties
        } else {
            self.expect_kw("NO")?;
            self.expect_kw("OTHERS")?;
            Exclude::None
        };
        Ok(Some(Box::new(Frame {
            unit,
            start,
            end,
            exclude,
            descending: order.first().is_some_and(|key| key.descending),
            nulls: order.first().and_then(|key| key.nulls),
        })))
    }

    fn parse_frame_bound(&mut self) -> Result<Bound<ScalarExpr>, OxidbError> {
        if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(Bound::Current);
        }
        let unbounded = self.eat_kw("UNBOUNDED");
        let offset = if unbounded { None } else { Some(self.parse_expr()?) };
        if self.eat_kw("PRECEDING") {
            Ok(offset.map_or(Bound::First, Bound::Before))
        } else {
            self.expect_kw("FOLLOWING")?;
            Ok(offset.map_or(Bound::Last, Bound::After))
        }
    }
}

fn constant(expr: &ScalarExpr) -> bool {
    match expr {
        ScalarExpr::Int(_) | ScalarExpr::Float(_) | ScalarExpr::Decimal(_) => true,
        ScalarExpr::Param(_) | ScalarExpr::Str(_) => true,
        ScalarExpr::Unary { expr, .. } | ScalarExpr::Cast { expr, .. } => constant(expr),
        ScalarExpr::Binary { left, right, .. } => constant(left) && constant(right),
        _ => false,
    }
}

impl Frame<ScalarExpr> {
    pub(super) fn resolve(&self, params: &[DataType]) -> Result<Frame<DataType>, OxidbError> {
        let offset = |expr: &ScalarExpr| {
            if !constant(expr) {
                return Err(OxidbError::SqlParsing(
                    "Window offsets require a constant expression or parameter".into(),
                ));
            }
            let value = eval_expr(expr, &EvalCtx::new(&[], &[], params), &mut 0)?;
            let valid = match &value {
                DataType::Integer(i) => *i >= 0,
                DataType::Decimal(d) => self.unit == Unit::Range && d.coefficient() >= 0,
                DataType::Float(f) => self.unit == Unit::Range && f.0.is_finite() && f.0 >= 0.0,
                DataType::Interval(v) => {
                    self.unit == Unit::Range && v.months >= 0 && v.days >= 0 && v.micros >= 0
                }
                _ => false,
            };
            if !valid {
                return Err(OxidbError::Execution("Invalid window frame offset".into()));
            }
            Ok(value)
        };
        let bind = |b: &Bound<ScalarExpr>| -> Result<_, OxidbError> {
            Ok(match b {
                Bound::First => Bound::First,
                Bound::Before(expr) => Bound::Before(offset(expr)?),
                Bound::Current => Bound::Current,
                Bound::After(expr) => Bound::After(offset(expr)?),
                Bound::Last => Bound::Last,
            })
        };
        Ok(Frame {
            unit: self.unit,
            start: bind(&self.start)?,
            end: bind(&self.end)?,
            exclude: self.exclude,
            descending: self.descending,
            nulls: self.nulls,
        })
    }
}
