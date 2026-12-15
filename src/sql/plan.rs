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
    pub seq_cost: f64,
    pub index_cost: Option<f64>,
    pub filtered_rows: usize,
    pub estimated_rows: usize,
}

impl Plan {
    ///Only pass a row budget if output can stop without a blocking sort.
    pub fn bind(
        table: &Table,
        filter: Option<Expr<String>>,
        budget: Option<usize>,
    ) -> Result<Self> {
        let filter = filter.map(|term| term.bind(table)).transpose()?;
        let bounds = filter.as_ref().and_then(|term| term.intervals(table.key));
        let rows = table.rows;
        let depth = (rows.max(1) as f64).log(table.order as f64).ceil().max(1.0);
        //Finite intervals have at most one row per integer. With no histogram,
        //assume a third of the table for a one-sided range or residual-only scan.
        let matches = match &bounds {
            Some(ranges) => ranges.iter().fold(0usize, |acc, &(lo, hi)| {
                let width = lo.abs_diff(hi).saturating_add(1).min(rows as u64) as usize;
                let count = match (lo, hi) {
                    (i64::MIN, i64::MAX) => rows,
                    (i64::MIN, _) | (_, i64::MAX) => width.min(rows.div_ceil(3)),
                    _ => width,
                };
                acc.saturating_add(count).min(rows)
            }),
            None if filter.is_some() => rows.div_ceil(3),
            None => rows,
        };
        let filtered_rows = matches.min(budget.unwrap_or(usize::MAX));
        //Estimate the fraction of uniformly distributed input needed to fill
        //a limit. A sequential scan descends once to reach the first leaf.
        let prefix = |input: usize| {
            if budget == Some(0) {
                0
            } else if filtered_rows < matches {
                ((input as u128 * filtered_rows as u128).div_ceil(matches as u128)) as usize
            } else {
                input
            }
        };
        let seq_cost = if budget == Some(0) {
            0.
        } else {
            depth + prefix(rows) as f64
        };
        let index_cost = bounds
            .as_ref()
            .map(|ranges| depth * prefix(ranges.len()) as f64 + filtered_rows as f64);
        //Prefer a direct point probe on ties. A broad interval over the entire
        //key domain has no advantage over one forward leaf traversal.
        let intervals = bounds.filter(|ranges| {
            index_cost.is_some_and(|cost| {
                cost < seq_cost
                    || (cost == seq_cost && matches!(ranges.as_slice(), [(lo, hi)] if lo == hi))
            })
        });
        let (cost, estimated_rows) = if intervals.is_some() {
            (index_cost.unwrap(), filtered_rows)
        } else {
            (seq_cost, prefix(rows))
        };
        Ok(Self {
            intervals,
            filter,
            cost,
            seq_cost,
            index_cost,
            filtered_rows,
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

    pub fn has_filter(&self) -> bool {
        self.filter.is_some()
    }
}
