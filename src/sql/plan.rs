//! A predicate is bound to column offsets once. Disjoint integer intervals
//! describe the candidate primary keys; the complete predicate is evaluated
//! on each candidate, including any non-key terms.
use anyhow::Result;

use super::catalog::{Index, Row, Scalar, Table};
use super::lexer::Op;
use super::parser::Expr;
use crate::btree::key;
use crate::storage::PageId;

type Interval = (i64, i64);

impl Expr<usize> {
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
            _ => None,
        }
    }
}

fn scale(input: usize, matches: usize, rows: usize) -> usize {
    ((input as u128 * matches as u128).div_ceil(rows.max(1) as u128)) as usize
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

pub(super) struct Secondary {
    pub name: String,
    pub root: PageId,
    pub low: Vec<u8>,
    pub high: Option<Vec<u8>>,
    pub prefix: usize,
    pub ordered_by_pk: bool,
    rows: usize,
    cost: f64,
}

impl Expr<usize> {
    fn conjuncts<'a>(&'a self, terms: &mut Vec<&'a Self>) {
        if let Self::And(children) = self {
            for child in children {
                child.conjuncts(terms);
            }
        } else {
            terms.push(self);
        }
    }
}

impl Secondary {
    //Equality components delimit a prefix. Intersect every useful lower
    //and upper bound for the next column; never push across OR or NOT.
    fn candidate(
        index: &Index,
        terms: &[&Expr<usize>],
        table: &Table,
        depth: f64,
        budget: Option<usize>,
        pk_order: bool,
    ) -> Option<Self> {
        let rows = table.rows;
        let mut low = vec![];
        let mut high = None;
        let mut prefix = 0;
        let mut estimate = rows;
        let mut range = false;
        for &col in &index.columns {
            let eq = terms.iter().find_map(|expr| match expr {
                Expr::Compare(i, Op::Eq, v) if *i == col && *v != Scalar::Null => Some(v),
                Expr::IsNull(i, false) if *i == col => Some(&Scalar::Null),
                _ => None,
            });
            if let Some(v) = eq {
                low.extend(key::encode(std::slice::from_ref(v)));
                high = key::successor(&low);
                prefix += 1;
                estimate = table.stats.as_ref().map_or_else(
                    || estimate.div_ceil(16),
                    |stats| scale(estimate, stats.columns[col].point(v), rows),
                );
                continue;
            }
            let base = low.clone();
            let (mut lower, mut upper) = (false, false);
            for term in terms {
                let mut bound = base.clone();
                match term {
                    Expr::Compare(i, op @ (Op::Gt | Op::Ge | Op::Lt | Op::Le), v)
                        if *i == col && *v != Scalar::Null =>
                    {
                        bound.extend(key::encode(std::slice::from_ref(v)));
                        if matches!(op, Op::Gt | Op::Le) {
                            bound = key::successor(&bound)?;
                        }
                        if matches!(op, Op::Gt | Op::Ge) {
                            low = low.max(bound);
                            lower = true;
                        } else {
                            if high.as_ref().is_none_or(|old| old > &bound) {
                                high = Some(bound);
                            }
                            upper = true;
                        }
                    }
                    Expr::IsNull(i, true) if *i == col => lower = true,
                    _ => {}
                }
            }
            range = lower || upper;
            if range {
                //Every comparison excludes the NULL run, including x < value.
                let mut null = base;
                null.extend(key::encode(&[Scalar::Null]));
                low = low.max(key::successor(&null)?);
                estimate = table
                    .stats
                    .as_ref()
                    .and_then(|stats| stats.columns[col].estimate(rows, col, terms))
                    .map_or_else(
                        || estimate.div_ceil(if lower && upper { 8 } else { 3 }),
                        |count| scale(estimate, count, rows),
                    );
            }
            break;
        }
        if prefix == 0 && !range {
            return None;
        }
        if high.as_ref().is_some_and(|end| end <= &low) {
            estimate = 0;
        }
        let ordered_by_pk = prefix == index.columns.len();
        //A primary-order request can stop a sequential cursor early even
        //when this candidate would need to consume all rows for a sort.
        let estimated = if pk_order && !ordered_by_pk {
            estimate
        } else {
            estimate.min(budget.unwrap_or(usize::MAX))
        };
        //A lookup pays for one seek plus a primary descent per candidate.
        //Shared upper levels get a lower weight than a random leaf fetch.
        let cost =
            depth + estimated as f64 * (1.2 + 0.20 * depth) + 0.01 * index.columns.len() as f64;
        Some(Self {
            name: index.name.clone(),
            root: index.root,
            low,
            high,
            prefix,
            ordered_by_pk,
            rows: estimated,
            cost,
        })
    }
    pub fn detail(&self) -> String {
        format!(
            "{} (equality prefix {}, primary key lookup)",
            self.name, self.prefix
        )
    }
}

pub(super) struct Plan {
    pub secondary: Option<Secondary>,
    pub secondary_cost: Option<f64>,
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
        Self::ordered(table, filter, budget, false)
    }

    pub fn ordered(
        table: &Table,
        filter: Option<Expr<String>>,
        budget: Option<usize>,
        pk_order: bool,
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
                let count = if let Some(stats) = &table.stats {
                    width.min(stats.columns[table.key].interval(lo, hi))
                } else {
                    match (lo, hi) {
                        (i64::MIN, i64::MAX) => rows,
                        (i64::MIN, _) | (_, i64::MAX) => width.min(rows.div_ceil(3)),
                        _ => width,
                    }
                };
                acc.saturating_add(count).min(rows)
            }),
            None if filter.is_some() => rows.div_ceil(3),
            None => rows,
        };
        let mut terms = vec![];
        if let Some(expr) = &filter {
            expr.conjuncts(&mut terms);
        }
        let index_rows = matches;
        let matches = if let Some(stats) = &table.stats {
            let mut found = bounds.is_some();
            let mut n = if found { index_rows } else { rows };
            for (col, dist) in stats.columns.iter().enumerate() {
                if col == table.key && bounds.is_some() {
                    continue;
                }
                if let Some(count) = dist.estimate(rows, col, &terms) {
                    n = scale(n, count, rows);
                    found = true;
                }
            }
            if found {
                n
            } else {
                matches
            }
        } else {
            matches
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
            .map(|ranges| depth * prefix(ranges.len()) as f64 + prefix(index_rows) as f64);
        //Prefer a direct point probe on ties. A broad interval over the entire
        //key domain has no advantage over one forward leaf traversal.
        let intervals = bounds.filter(|ranges| {
            index_cost.is_some_and(|cost| {
                cost < seq_cost
                    || (cost == seq_cost && matches!(ranges.as_slice(), [(lo, hi)] if lo == hi))
            })
        });
        let (cost, estimated_rows) = if intervals.is_some() {
            (index_cost.unwrap(), prefix(index_rows))
        } else {
            (seq_cost, prefix(rows))
        };
        let candidate = table
            .indexes
            .iter()
            .filter_map(|index| Secondary::candidate(index, &terms, table, depth, budget, pk_order))
            .min_by(|a, b| a.cost.total_cmp(&b.cost));
        let secondary_cost = candidate.as_ref().map(|c| c.cost);
        let secondary = candidate.filter(|c| c.cost < cost);
        let (intervals, cost, estimated_rows, filtered_rows) = if let Some(c) = &secondary {
            (None, c.cost, c.rows, c.rows.min(matches))
        } else {
            (intervals, cost, estimated_rows, filtered_rows)
        };
        Ok(Self {
            secondary,
            secondary_cost,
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
        if self.secondary.is_some() {
            "SECONDARY_INDEX_SCAN"
        } else if self.intervals.is_some() {
            "INDEX_SCAN"
        } else {
            "SEQ_SCAN"
        }
    }

    pub fn matches(&self, row: &Row) -> bool {
        self.filter.as_ref().is_none_or(|p| p.matches(row))
    }

    pub fn point_probes(&self) -> bool {
        self.intervals
            .as_ref()
            .is_some_and(|ranges| !ranges.is_empty() && ranges.iter().all(|(lo, hi)| lo == hi))
    }

    pub fn has_filter(&self) -> bool {
        self.filter.is_some()
    }
}
