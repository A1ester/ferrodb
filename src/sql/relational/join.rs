//! An equality conjunct selects candidate pairs. ON still decides every
//! match, including whether a preserved row needs a null-extended partner.
use crate::sql::spill::{fanout, weight, Rows};
use crate::sql::QueryResult;
use anyhow::Result;
use std::collections::HashMap;

use crate::btree::key;
use crate::sql::catalog::{Row, Scalar};
use crate::sql::lexer::Op;
use crate::sql::parser::Expr;

pub(super) struct Join {
    pub(super) predicate: Expr<usize>,
    keys: Vec<(usize, usize)>,
    pub(super) outer: bool,
    pub(super) cardinality: Option<usize>,
    pub(super) layout: Vec<(usize, usize)>,
    pub(super) sequence: Option<String>,
    right_width: usize,
}

fn equalities(expr: &Expr<usize>, boundary: usize, keys: &mut Vec<(usize, usize)>) {
    match expr {
        Expr::Columns(a, Op::Eq, b) => {
            let (&i, &j) = (a.min(b), a.max(b));
            if i < boundary && j >= boundary {
                keys.push((i, j - boundary));
            }
        }
        Expr::And(terms) => {
            for term in terms {
                equalities(term, boundary, keys);
            }
        }
        //Under OR and NOT a non-equal pair can still satisfy ON.
        _ => {}
    }
}

impl Join {
    pub fn new(predicate: Expr<usize>, outer: bool, boundary: usize, right_width: usize) -> Self {
        let mut keys = Vec::new();
        equalities(&predicate, boundary, &mut keys);
        Self {
            predicate,
            keys,
            outer,
            right_width,
            cardinality: None,
            layout: Vec::new(),
            sequence: None,
        }
    }

    pub fn name(&self) -> &'static str {
        if self.keys.is_empty() {
            "NestedLoopJoin"
        } else {
            "HashJoin"
        }
    }

    pub fn estimate(&self, left: usize, right: usize) -> (usize, f64) {
        let work = if self.keys.is_empty() {
            left.saturating_mul(right)
        } else {
            left.saturating_add(right)
        };
        let candidates = if left == 0 || right == 0 {
            0
        } else if self.keys.is_empty() {
            work.div_ceil(3)
        } else {
            left.max(right)
        };
        let rows = if self.outer {
            candidates.max(left)
        } else {
            candidates
        };
        if let Some(expected) = self.cardinality {
            (expected, work as f64 + expected as f64)
        } else {
            (rows, work as f64)
        }
    }

    pub fn details(&self, left: usize, right: usize) -> String {
        let kind = if self.outer { "LEFT" } else { "INNER" };
        if self.keys.is_empty() {
            return format!("{kind} • evaluate ON for each pair");
        }
        let build = if left < right { "left" } else { "right" };
        let mut detail = format!("{kind} • build {build} • {} equality keys", self.keys.len());
        if let Some(seq) = &self.sequence {
            detail.push_str(" • join order ");
            detail.push_str(seq);
        }
        detail
    }

    fn hash_key(&self, row: &Row, is_left: bool) -> Option<Vec<u8>> {
        let mut values = Vec::with_capacity(self.keys.len());
        for &(a, b) in &self.keys {
            let value = &row[if is_left { a } else { b }];
            if matches!(value, Scalar::Null) {
                return None;
            }
            values.push(value.clone());
        }
        Some(key::encode(&values))
    }

    pub fn run(
        &self,
        left: Rows,
        right: Rows,
        budget: usize,
        stats: &mut QueryResult,
    ) -> Result<Rows> {
        let mut out = Rows::default();
        let cap = budget / 4;
        let parts = if self.keys.is_empty() {
            1
        } else {
            fanout(left.weight.min(right.weight), cap)
        };
        if parts == 1 {
            self.partition(left, right, cap, &mut out, stats)?;
        } else {
            //Grace hash join. The same hash on either input directs every
            //possible match into one pair of bounded-fanout partitions.
            let l = left.partition(parts, |row| self.hash_key(row, true), stats)?;
            let r = right.partition(parts, |row| self.hash_key(row, false), stats)?;
            for (a, b) in l.into_iter().zip(r) {
                self.partition(a, b, cap, &mut out, stats)?;
            }
        }
        Ok(out)
    }

    fn partition(
        &self,
        left: Rows,
        right: Rows,
        cap: usize,
        out: &mut Rows,
        stats: &mut QueryResult,
    ) -> Result<()> {
        if left.count == 0 || (right.count == 0 && !self.outer) {
            return Ok(());
        }
        //If neither side fits, tile the preserved side and stream the other
        //partition for each block. A single hot key cannot recurse forever.
        //Right builds are possible only when the entire right side fits.
        let build_left = right.weight > cap || (left.count < right.count && left.weight <= cap);
        let (build, mut probe) = if build_left {
            (left, right)
        } else {
            (right, left)
        };
        let mut source = build.stream()?;
        loop {
            let mut block = Vec::new();
            let mut bytes = 0usize;
            for row in source.by_ref() {
                let row = row?;
                bytes = bytes.saturating_add(weight(&row));
                block.push(row);
                if build_left && bytes >= cap {
                    break;
                }
            }
            if block.is_empty() && build_left {
                break;
            }
            let mut buckets: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
            if !self.keys.is_empty() {
                for (i, row) in block.iter().enumerate() {
                    if let Some(key) = self.hash_key(row, build_left) {
                        buckets.entry(key).or_default().push(i);
                    }
                }
            }
            let mut hits = vec![false; block.len()];
            let mut emit = |row: Row| out.push(row, cap / 2, stats);
            let extend = |left: &Row| {
                let mut padded = left.clone();
                padded.resize(padded.len() + self.right_width, Scalar::Null);
                padded
            };
            probe.visit(|row| {
                let mut matched = false;
                let mut test = |i: usize| -> Result<()> {
                    let (l, r) = if build_left {
                        (&block[i], row)
                    } else {
                        (row, &block[i])
                    };
                    let mut joined: Row = l.iter().chain(r).cloned().collect();
                    if self.predicate.matches(&joined) {
                        for &(a, b) in &self.layout {
                            joined.swap(a, b);
                        }
                        emit(joined)?;
                        hits[i] = true;
                        matched = true;
                    }
                    Ok(())
                };
                if self.keys.is_empty() {
                    for i in 0..block.len() {
                        test(i)?;
                    }
                } else if let Some(indices) = self
                    .hash_key(row, !build_left)
                    .and_then(|k| buckets.get(&k))
                {
                    for &i in indices {
                        test(i)?;
                    }
                }
                if self.outer && !build_left && !matched {
                    emit(extend(row))?;
                }
                Ok(())
            })?;
            if !build_left {
                break;
            }
            if self.outer {
                for (row, hit) in block.iter().zip(hits) {
                    if !hit {
                        emit(extend(row))?;
                    }
                }
            }
        }
        Ok(())
    }
}
