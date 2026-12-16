//! An equality conjunct selects candidate pairs. ON still decides every
//! match, including whether a preserved row needs a null-extended partner.
use std::collections::HashMap;

use crate::btree::key;
use crate::sql::catalog::{Row, Scalar};
use crate::sql::lexer::Op;
use crate::sql::parser::Expr;

pub(super) struct Join {
    predicate: Expr<usize>,
    keys: Vec<(usize, usize)>,
    outer: bool,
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
        (rows, work as f64)
    }

    pub fn details(&self, left: usize, right: usize) -> String {
        let kind = if self.outer { "LEFT" } else { "INNER" };
        if self.keys.is_empty() {
            return format!("{kind} • evaluate ON for each pair");
        }
        let build = if left < right { "left" } else { "right" };
        format!("{kind} • build {build} • {} equality keys", self.keys.len())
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

    pub fn run(&self, left: &[Row], right: &[Row]) -> Vec<Row> {
        //Per-left-row buckets keep output in input order regardless of which
        //side was smaller, and account for residual predicates before padding.
        let mut hits = vec![Vec::new(); left.len()];
        let mut pair = |l: usize, r: usize| {
            let joined: Row = left[l].iter().chain(&right[r]).cloned().collect();
            if self.predicate.matches(&joined) {
                hits[l].push(joined);
            }
        };
        if self.keys.is_empty() {
            for i in 0..left.len() {
                for j in 0..right.len() {
                    pair(i, j);
                }
            }
        } else {
            let build_left = left.len() < right.len();
            let (build, probe) = if build_left {
                (left, right)
            } else {
                (right, left)
            };
            let mut buckets: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
            for (i, row) in build.iter().enumerate() {
                if let Some(key) = self.hash_key(row, build_left) {
                    buckets.entry(key).or_default().push(i);
                }
            }
            for (i, row) in probe.iter().enumerate() {
                if let Some(key) = self.hash_key(row, !build_left) {
                    if let Some(indices) = buckets.get(&key) {
                        for &j in indices {
                            if build_left {
                                pair(j, i);
                            } else {
                                pair(i, j);
                            }
                        }
                    }
                }
            }
        }
        if self.outer {
            for (matches, row) in hits.iter_mut().zip(left) {
                if matches.is_empty() {
                    let mut extended = row.clone();
                    extended.resize(row.len() + self.right_width, Scalar::Null);
                    matches.push(extended);
                }
            }
        }
        hits.into_iter().flatten().collect()
    }
}
