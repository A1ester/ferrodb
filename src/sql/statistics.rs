//! Exact NDVs and equal-depth histograms over a transaction's visible rows.
use super::catalog::{Scalar, Table};
use super::lexer::Op;
use super::parser::Expr;
use super::spill::{self, Rows};
use super::{Database, QueryResult};
use crate::btree::BPlusTree;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const MAX_BUCKETS: usize = 32;

//Snapshots share immutable histograms. Only the optional value itself
//appears on disk, so no pointer identity can leak into the catalog.
pub(super) mod shared {
    use super::TableStats;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(
        stats: &Option<Arc<TableStats>>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        stats.as_deref().serialize(out)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        input: D,
    ) -> Result<Option<Arc<TableStats>>, D::Error> {
        Ok(Option::<TableStats>::deserialize(input)?.map(Arc::new))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TableStats {
    pub rows: usize,
    pub columns: Vec<ColumnStats>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ColumnStats {
    pub ndv: usize,
    pub nulls: usize,
    pub min: Scalar,
    pub max: Scalar,
    pub buckets: Vec<Bucket>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Bucket {
    pub low: Scalar,
    pub high: Scalar,
    pub rows: usize,
    pub ndv: usize,
    low_count: usize,
    high_count: usize,
}

impl Database {
    pub(super) fn analyze(&mut self, name: Option<String>) -> Result<QueryResult> {
        let mut result = QueryResult::new("ANALYZE", name.as_deref());
        result.columns = [
            "table", "column", "rows", "ndv", "nulls", "min", "max", "buckets",
        ]
        .map(str::to_owned)
        .into();
        if let Some(name) = &name {
            self.catalog.get(name)?;
        }
        //Scan the tree once. Keep only one projected sort active at a time.
        //Both the input spool and external runs use the spill accounting.
        let cap = (self.work_mem / 3).max(1);
        for table in self.catalog.0.values_mut().filter(|t| {
            name.as_ref()
                .is_none_or(|n| n.eq_ignore_ascii_case(&t.name))
        }) {
            let mut input = Rows::default();
            let primary = BPlusTree::open(table.root, table.order);
            for item in primary.cursor(&mut self.pool, None, None) {
                let (key, data) = item?;
                input.push(table.decode(key, &data)?, cap, &mut result)?;
            }
            ensure!(
                input.count == table.rows,
                "ANALYZE row count mismatch for {}",
                table.name
            );
            result.scanned_rows += input.count;
            let mut columns = Vec::with_capacity(table.columns.len());
            for (i, col) in table.columns.iter().enumerate() {
                let mut values = Rows::default();
                let mut width = 0;
                input.visit(|row| {
                    if row[i] != Scalar::Null {
                        if let Scalar::Text(s) = &row[i] {
                            width = width.max(s.len());
                        }
                        values.push(vec![row[i].clone()], cap, &mut result)?;
                    }
                    Ok(())
                })?;
                let non_null = values.count;
                //A large TEXT boundary should not be multiplied by 32 in
                //the catalog. Always retain exact extrema even on overflow.
                let bins = non_null.min((cap / (width.max(1) * 2)).clamp(1, MAX_BUCKETS));
                let sorted = spill::sort(values.stream()?, &[(0, false)], None, cap, &mut result)?;
                let stats = ColumnStats::collect(sorted, table.rows, non_null, bins)?;
                result.rows.push(vec![
                    json!(table.name),
                    json!(col.name),
                    json!(table.rows),
                    json!(stats.ndv),
                    json!(stats.nulls),
                    stats.min.to_json(),
                    stats.max.to_json(),
                    json!(stats.buckets.len()),
                ]);
                columns.push(stats);
            }
            table.stats = Some(
                TableStats {
                    rows: table.rows,
                    columns,
                }
                .into(),
            );
        }
        Ok(result)
    }
}

impl TableStats {
    pub fn json(&self, table: &Table) -> Value {
        json!({"rows":self.rows,"columns": self.columns.iter().zip(&table.columns).map(|(s,c)| json!({
            "name":c.name,"ndv":s.ndv,"nulls":s.nulls,"min":s.min.to_json(),"max":s.max.to_json(),
            "buckets":s.buckets.iter().map(|b|json!({"low":b.low.to_json(),"high":b.high.to_json(),"rows":b.rows,"ndv":b.ndv})).collect::<Vec<_>>()
        })).collect::<Vec<_>>()})
    }

    pub fn validate(&self, table: &Table) -> Result<()> {
        ensure!(
            self.rows == table.rows && self.columns.len() == table.columns.len(),
            "inconsistent table statistics"
        );
        for (s, c) in self.columns.iter().zip(&table.columns) {
            ensure!(
                s.buckets.len() <= MAX_BUCKETS
                    && s.nulls <= self.rows
                    && s.ndv <= self.rows - s.nulls,
                "invalid column statistics"
            );
            let mut count = s.nulls;
            let mut distinct = 0usize;
            let mut prev = None;
            for b in &s.buckets {
                for v in [&b.low, &b.high] {
                    ensure!(
                        v.kind() == Some(c.kind) && !matches!(v,Scalar::Float(n) if !n.is_finite()),
                        "invalid histogram endpoint"
                    );
                }
                ensure!(
                    b.low.compare(&b.high).is_le()
                        && prev.is_none_or(|v: &Scalar| v.compare(&b.low).is_le())
                        && b.rows > 0
                        && b.rows <= self.rows
                        && (1..=b.rows).contains(&b.ndv)
                        && (b.ndv == 1) == (b.low == b.high)
                        && b.low_count > 0
                        && b.high_count > 0
                        && b.low_count <= b.rows
                        && b.high_count <= b.rows
                        && if b.ndv == 1 {
                            b.low_count == b.rows && b.high_count == b.rows
                        } else {
                            b.low_count <= b.rows - b.high_count
                                && b.ndv - 2 <= b.rows - b.low_count - b.high_count
                        },
                    "invalid histogram bucket"
                );
                distinct = distinct.saturating_add(b.ndv - usize::from(prev == Some(&b.low)));
                count = count.saturating_add(b.rows);
                prev = Some(&b.high);
            }
            ensure!(
                count == self.rows
                    && distinct == s.ndv
                    && s.min == *s.buckets.first().map_or(&Scalar::Null, |b| &b.low)
                    && s.max == *prev.unwrap_or(&Scalar::Null),
                "invalid histogram totals"
            );
        }
        Ok(())
    }
}

impl ColumnStats {
    fn collect(
        values: impl Iterator<Item = Result<Vec<Scalar>>>,
        total: usize,
        n: usize,
        bins: usize,
    ) -> Result<Self> {
        let mut buckets = Vec::<Bucket>::with_capacity(bins);
        let mut ndv = 0;
        let mut end = 0;
        for (i, value) in values.enumerate() {
            let x = value?
                .pop()
                .ok_or_else(|| anyhow::anyhow!("empty statistics sample"))?;
            let different = buckets.last().is_none_or(|b| b.high != x);
            ndv += usize::from(different);
            if i == end {
                //Give one extra row to each of the first n % bins buckets.
                end += n / bins + usize::from(buckets.len() < n % bins);
                buckets.push(Bucket {
                    low: x.clone(),
                    high: x,
                    rows: 1,
                    ndv: 1,
                    low_count: 1,
                    high_count: 1,
                });
            } else if let Some(b) = buckets.last_mut() {
                b.rows += 1;
                if different {
                    b.ndv += 1;
                    b.high = x;
                    b.high_count = 1;
                } else {
                    b.high_count += 1;
                    if b.ndv == 1 {
                        b.low_count += 1;
                    }
                }
            }
        }
        Ok(Self {
            ndv,
            nulls: total - n,
            min: buckets.first().map_or(Scalar::Null, |b| b.low.clone()),
            max: buckets.last().map_or(Scalar::Null, |b| b.high.clone()),
            buckets,
        })
    }

    //Number of non-null rows strictly below and equal to x. Values that
    //straddle bucket cuts have exact frequencies at both boundaries.
    fn rank(&self, x: &Scalar) -> (f64, f64) {
        let (mut below, mut equal) = (0., 0.);
        for b in &self.buckets {
            if x.compare(&b.low).is_lt() {
                break;
            }
            if x.compare(&b.high).is_gt() {
                below += b.rows as f64;
                continue;
            }
            if x == &b.low {
                equal += b.low_count as f64;
                continue;
            }
            if x == &b.high {
                below += (b.rows - b.high_count) as f64;
                equal += b.high_count as f64;
                continue;
            }
            below += b.low_count as f64;
            if b.ndv > 2 {
                let rem = (b.rows - b.low_count - b.high_count) as f64;
                let freq = rem / (b.ndv - 2) as f64;
                let fraction = match (&b.low, x, &b.high) {
                    (Scalar::Int(l), Scalar::Int(k), Scalar::Int(h)) => {
                        l.abs_diff(*k) as f64 / l.abs_diff(*h) as f64
                    }
                    (Scalar::Float(l), Scalar::Float(k), Scalar::Float(h))
                        if (h - l).is_finite() =>
                    {
                        (k - l) / (h - l)
                    }
                    _ => 0.5,
                };
                below += ((fraction * (b.ndv - 1) as f64 - 1.) * freq).clamp(0., rem - freq);
                equal += freq;
            }
            break;
        }
        (below, equal)
    }
    pub fn point(&self, x: &Scalar) -> usize {
        if x == &Scalar::Null {
            self.nulls
        } else {
            self.rank(x).1.ceil() as usize
        }
    }
    pub fn interval(&self, lo: i64, hi: i64) -> usize {
        let (below, eq) = self.rank(&Scalar::Int(hi));
        (below + eq - self.rank(&Scalar::Int(lo)).0).round() as usize
    }

    //Intersect conjuncts as rank intervals before combining independent
    //columns. This avoids multiplying two bounds on the same column.
    pub fn estimate(&self, total: usize, col: usize, terms: &[&Expr<usize>]) -> Option<usize> {
        let (mut lo, mut hi) = (0f64, (total - self.nulls) as f64);
        let (mut nulls, mut non_null) = (true, true);
        for term in terms {
            match term {
                Expr::Compare(i, op, x) if col == *i && *op != Op::Ne => {
                    if *x == Scalar::Null {
                        return Some(0);
                    }
                    nulls = false;
                    let (less, eq) = self.rank(x);
                    if matches!(op, Op::Ge | Op::Eq) {
                        lo = lo.max(less)
                    }
                    if matches!(op, Op::Gt) {
                        lo = lo.max(less + eq)
                    }
                    if matches!(op, Op::Lt) {
                        hi = hi.min(less)
                    }
                    if matches!(op, Op::Le | Op::Eq) {
                        hi = hi.min(less + eq)
                    }
                }
                Expr::IsNull(i, negated) if col == *i => {
                    if *negated {
                        nulls = false
                    } else {
                        non_null = false
                    }
                }
                _ => {}
            }
        }
        match (nulls, non_null) {
            (true, true) => None,
            (true, false) => Some(self.nulls),
            (false, true) => Some((hi - lo).ceil() as usize),
            (false, false) => Some(0),
        }
    }
}
