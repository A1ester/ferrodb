//! Binding happens even for empty inputs. NULL propagation is independent of
//! the total order used by sorting, grouping and physical index keys.
use super::catalog::{Column, Row, Scalar, Table};
use super::lexer::Op;
use super::parser::Expr;
use anyhow::{ensure, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Truth {
    True,
    False,
    Unknown,
}

impl std::ops::Not for Truth {
    type Output = Self;
    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }
}
impl From<bool> for Truth {
    fn from(value: bool) -> Self {
        if value {
            Self::True
        } else {
            Self::False
        }
    }
}

impl Truth {
    pub(super) fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }
    pub(super) fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
    pub(super) fn is_null(value: &Scalar, negated: bool) -> Self {
        (matches!(value, Scalar::Null) != negated).into()
    }
    pub(super) fn compare(a: &Scalar, op: Op, b: &Scalar) -> Self {
        if matches!(a, Scalar::Null) || matches!(b, Scalar::Null) {
            return Self::Unknown;
        }
        let cmp = a.compare(b);
        match op {
            Op::Eq => cmp.is_eq(),
            Op::Ne => cmp.is_ne(),
            Op::Lt => cmp.is_lt(),
            Op::Le => cmp.is_le(),
            Op::Gt => cmp.is_gt(),
            Op::Ge => cmp.is_ge(),
        }
        .into()
    }
}

impl Expr<String> {
    pub(super) fn bind(self, table: &Table) -> Result<Expr<usize>> {
        self.resolve(&mut |name| {
            let i = table.index(name)?;
            Ok((i, table.columns[i].clone()))
        })
    }

    pub(super) fn resolve(
        self,
        lookup: &mut impl FnMut(&str) -> Result<(usize, Column)>,
    ) -> Result<Expr<usize>> {
        Ok(match self {
            Self::Compare(name, op, value) => {
                let (i, column) = lookup(&name)?;
                Expr::Compare(i, op, value.coerce(&column)?)
            }
            Self::Columns(a, op, b) => {
                let (i, x) = lookup(&a)?;
                let (j, y) = lookup(&b)?;
                ensure!(x.kind == y.kind, "incompatible columns: {a} and {b}");
                Expr::Columns(i, op, j)
            }
            Self::Literal(mut a, op, mut b) => {
                match (&a, &b) {
                    (Scalar::Int(x), Scalar::Float(_)) => a = Scalar::Float(*x as f64),
                    (Scalar::Float(_), Scalar::Int(y)) => b = Scalar::Float(*y as f64),
                    _ => ensure!(
                        a.kind().is_none() || b.kind().is_none() || a.kind() == b.kind(),
                        "incompatible literals"
                    ),
                }
                Expr::Literal(a, op, b)
            }
            Self::IsNull(name, negated) => Expr::IsNull(lookup(&name)?.0, negated),
            Self::LiteralNull(value, negated) => Expr::LiteralNull(value, negated),
            Self::Not(child) => Expr::Not(Box::new(child.resolve(lookup)?)),
            Self::And(v) => Expr::And(
                v.into_iter()
                    .map(|expr| expr.resolve(lookup))
                    .collect::<Result<_>>()?,
            ),
            Self::Or(v) => Expr::Or(
                v.into_iter()
                    .map(|expr| expr.resolve(lookup))
                    .collect::<Result<_>>()?,
            ),
        })
    }
}

impl Expr<usize> {
    pub(super) fn matches(&self, row: &Row) -> bool {
        self.eval(row) == Truth::True
    }
    fn eval(&self, row: &Row) -> Truth {
        match self {
            Self::And(v) => {
                let mut value = Truth::True;
                for e in v {
                    value = value.and(e.eval(row));
                    if value == Truth::False {
                        break;
                    }
                }
                value
            }
            Self::Or(v) => {
                let mut value = Truth::False;
                for e in v {
                    value = value.or(e.eval(row));
                    if value == Truth::True {
                        break;
                    }
                }
                value
            }
            Self::Not(v) => !v.eval(row),
            Self::IsNull(i, neg) => Truth::is_null(&row[*i], *neg),
            Self::LiteralNull(v, neg) => Truth::is_null(v, *neg),
            Self::Compare(i, op, b) => Truth::compare(&row[*i], *op, b),
            Self::Columns(i, op, j) => Truth::compare(&row[*i], *op, &row[*j]),
            Self::Literal(a, op, b) => Truth::compare(a, *op, b),
        }
    }
}
