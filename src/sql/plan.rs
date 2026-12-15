//! A predicate is bound to column offsets once. Disjoint integer intervals
//! describe the candidate primary keys; the complete predicate is evaluated
//! on each candidate, including any non-key terms.
use anyhow::Result;

use super::catalog::{Row, Scalar, Table};
use super::lexer::Op;
use super::parser::Expr;

type Interval = (i64, i64);

impl Expr<String> {
    fn bind(self, table: &Table) -> Result<Expr<usize>> {
        let bind_all = |terms: Vec<Self>| {
            terms
                .into_iter()
                .map(|item| item.bind(table))
                .collect::<Result<Vec<_>>>()
        };
        Ok(match self {
            Self::Compare(name, op, value) => {
                let i = table.index(&name)?;
                Expr::Compare(i, op, value.coerce(&table.columns[i])?)
            }
            Self::And(v) => Expr::And(bind_all(v)?),
            Self::Or(v) => Expr::Or(bind_all(v)?),
        })
    }
}

impl Expr<usize> {
    fn matches(&self, row: &Row) -> bool {
        match self {
            Self::And(terms) => terms.iter().all(|term| term.matches(row)),
            Self::Or(terms) => terms.iter().any(|term| term.matches(row)),
            Self::Compare(index, op, value) => {
                let cmp = row[*index].compare(value);
                match op {
                    Op::Eq => cmp.is_eq(),
                    Op::Ne => cmp.is_ne(),
                    Op::Lt => cmp.is_lt(),
                    Op::Le => cmp.is_le(),
                    Op::Gt => cmp.is_gt(),
                    Op::Ge => cmp.is_ge(),
                }
            }
        }
    }

    //None means no usable bound. Some([]) means no key can match.
    fn intervals(&self, key: usize) -> Option<Vec<Interval>> {
        match self {
            Self::Compare(i, op, Scalar::Int(k)) if *i == key => Some(match op {
                Op::Eq => vec![(*k, *k)],
                Op::Le => vec![(i64::MIN, *k)],
                Op::Ge => vec![(*k, i64::MAX)],
                Op::Gt => k
                    .checked_add(1)
                    .map(|low| (low, i64::MAX))
                    .into_iter()
                    .collect(),
                Op::Lt => k
                    .checked_sub(1)
                    .map(|high| (i64::MIN, high))
                    .into_iter()
                    .collect(),
                Op::Ne => return None,
            }),
            Self::Compare(..) => None,
            Self::And(v) => v
                .iter()
                .filter_map(|term| term.intervals(key))
                .reduce(intersect),
            Self::Or(v) => {
                let mut result = Vec::new();
                for term in v {
                    result.extend(term.intervals(key)?);
                }
                result.sort_unstable();
                let mut merged: Vec<Interval> = Vec::new();
                for (low, high) in result {
                    if let Some(last) = merged.last_mut().filter(|p| low <= p.1.saturating_add(1)) {
                        last.1 = last.1.max(high);
                    } else {
                        merged.push((low, high));
                    }
                }
                Some(merged)
            }
        }
    }
}

fn intersect(left: Vec<Interval>, right: Vec<Interval>) -> Vec<Interval> {
    let (mut i, mut j) = (0, 0);
    let mut output = Vec::new();
    while i < left.len() && j < right.len() {
        let lo = left[i].0.max(right[j].0);
        let hi = left[i].1.min(right[j].1);
        if lo <= hi {
            output.push((lo, hi));
        }
        if left[i].1 < right[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    output
}

pub(super) struct Plan {
    pub intervals: Option<Vec<Interval>>,
    filter: Option<Expr<usize>>,
    pub cost: f64,
    pub estimated_rows: usize,
}

impl Plan {
    pub fn bind(table: &Table, filter: Option<Expr<String>>) -> Result<Self> {
        let filter = filter.map(|term| term.bind(table)).transpose()?;
        let intervals = filter.as_ref().and_then(|term| term.intervals(table.key));
        //Estimates count logical work units: tree descents + candidates. With
        //no histogram, one third of a table is a heuristic for a range.
        let (cost, estimated_rows) = if let Some(ranges) = &intervals {
            let depth = (table.rows.max(1) as f64)
                .log(table.order as f64)
                .ceil()
                .max(1.0);
            let candidates = ranges
                .iter()
                .fold(0usize, |acc, (lo, hi)| {
                    let width = hi.abs_diff(*lo).saturating_add(1);
                    let count = width.min(table.rows.div_ceil(3) as u64) as usize;
                    acc.saturating_add(count)
                })
                .min(table.rows);
            (depth * ranges.len() as f64 + candidates as f64, candidates)
        } else {
            (table.rows as f64, table.rows)
        };
        Ok(Self {
            intervals,
            filter,
            cost,
            estimated_rows,
        })
    }

    pub fn name(&self) -> &'static str {
        if self.intervals.is_some() {
            "INDEX_SCAN"
        } else {
            "SEQ_SCAN"
        }
    }

    pub fn matches(&self, row: &Row) -> bool {
        self.filter.as_ref().is_none_or(|p| p.matches(row))
    }
}
