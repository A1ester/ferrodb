//! Multi-input and grouped execution. Base scans share the single-table
//! planner and cursor. Blocking operators consume their inputs in sequence.
mod aggregate;
mod bind;
mod join;

use std::cmp::Ordering;
use std::time::Instant;

use anyhow::Result;
use serde_json::json;

use super::catalog::Row;
use super::executor::read_input;
use super::parser::{Expr, Select, SelectMode};
use super::{Database, Operator, QueryResult};
use crate::storage::BufferPool;
use bind::Input;

struct Execution {
    mode: SelectMode,
    start: Instant,
    rows: Vec<Row>,
    result: QueryResult,
}

impl Execution {
    fn input(&mut self, pool: &mut BufferPool, input: &Input<'_>) -> Result<(Vec<Row>, Operator)> {
        let (rows, node, scanned) = read_input(pool, input.table, &input.plan, self.mode)?;
        self.result.estimated_cost += input.plan.cost;
        self.result.scanned_rows += scanned;
        Ok((rows, node))
    }

    //Branch roots contain all inputs consumed so far. No operator above the
    //leaf scans visits additional database pages.
    fn node(
        &self,
        name: &str,
        details: Option<String>,
        estimated_rows: usize,
        children: Vec<Operator>,
    ) -> Operator {
        let executed = self.mode != SelectMode::Explain;
        Operator {
            name: name.into(),
            details,
            estimated_rows,
            actual_rows: executed.then_some(self.rows.len()),
            pages: executed.then(|| children.iter().filter_map(|op| op.pages).sum()),
            elapsed_us: (self.mode == SelectMode::Analyze)
                .then(|| self.start.elapsed().as_secs_f64() * 1e6),
            children,
        }
    }

    fn filter(&mut self, name: &str, predicate: Expr<usize>, child: Operator) -> Operator {
        self.result.estimated_cost += child.estimated_rows as f64;
        self.rows.retain(|row| predicate.matches(row));
        self.node(name, None, child.estimated_rows.div_ceil(3), vec![child])
    }

    fn sort(&mut self, order: &[(usize, bool)], child: Operator) -> Operator {
        let n = child.estimated_rows;
        self.result.estimated_cost += n as f64 * (n.max(1) as f64).log2();
        self.rows.sort_by(|a, b| {
            for &(i, desc) in order {
                let cmp = a[i].compare(&b[i]);
                if !cmp.is_eq() {
                    return if desc { cmp.reverse() } else { cmp };
                }
            }
            Ordering::Equal
        });
        self.node("Sort", None, n, vec![child])
    }

    fn finish(
        mut self,
        mut op: Operator,
        projection: &[usize],
        columns: Vec<String>,
        limit: Option<usize>,
    ) -> QueryResult {
        if let Some(n) = limit {
            self.rows.truncate(n);
            op = self.node(
                "Limit",
                Some(n.to_string()),
                op.estimated_rows.min(n),
                vec![op],
            );
        }
        for row in &self.rows {
            let projected = projection.iter().map(|&i| row[i].to_json()).collect();
            if self.mode == SelectMode::Analyze {
                std::hint::black_box(projected);
            } else {
                self.result.rows.push(projected);
            }
        }
        op = self.node(
            "Project",
            Some(columns.join(", ")),
            op.estimated_rows,
            vec![op],
        );
        let result = &mut self.result;
        result.kind = match self.mode {
            SelectMode::Query => "query",
            SelectMode::Analyze => "analyze",
            SelectMode::Explain => "explain",
        }
        .into();
        if self.mode == SelectMode::Query {
            result.columns = columns;
        } else {
            result.columns = ["plan", "table", "estimated_rows", "estimated_cost"]
                .map(String::from)
                .into();
            let mut row = vec![
                json!(result.plan),
                json!(result.table),
                json!(op.estimated_rows),
                json!(result.estimated_cost),
            ];
            if self.mode == SelectMode::Analyze {
                result.columns.extend(
                    ["actual_rows", "scanned_rows", "pages", "elapsed_us"].map(String::from),
                );
                row.extend([
                    json!(op.actual_rows),
                    json!(result.scanned_rows),
                    json!(op.pages),
                    json!(op.elapsed_us),
                ]);
            }
            result.rows.push(row);
        }
        result.operator = Some(op);
        self.result
    }
}

impl Database {
    pub(super) fn relational(&mut self, select: Select) -> Result<QueryResult> {
        let mode = select.mode;
        let limit = select.limit;
        let bound = bind::bind(&self.catalog, select)?;
        let mut exec = Execution {
            mode,
            start: Instant::now(),
            rows: Vec::new(),
            result: QueryResult::new(bound.base.plan.name(), Some(&bound.base.table.name)),
        };
        let (rows, mut op) = exec.input(&mut self.pool, &bound.base)?;
        exec.rows = rows;
        for (join, input) in bound.joins {
            let (right, child) = exec.input(&mut self.pool, &input)?;
            let (estimated, work) = join.estimate(op.estimated_rows, child.estimated_rows);
            exec.result.estimated_cost += work;
            exec.result.plan = if join.name() == "HashJoin" {
                "HASH_JOIN"
            } else {
                "NESTED_LOOP_JOIN"
            }
            .into();
            let details = join.details(
                op.actual_rows.unwrap_or(op.estimated_rows),
                child.actual_rows.unwrap_or(child.estimated_rows),
            );
            if mode != SelectMode::Explain {
                exec.rows = join.run(&exec.rows, &right);
            }
            op = exec.node(join.name(), Some(details), estimated, vec![op, child]);
        }
        if let Some(predicate) = bound.filter {
            op = exec.filter("Filter", predicate, op);
        }
        if let Some(agg) = bound.aggregate {
            exec.result.estimated_cost += op.estimated_rows as f64;
            if mode != SelectMode::Explain {
                exec.rows = agg.run(exec.rows)?;
            }
            op = exec.node(
                "Aggregate",
                Some(agg.details()),
                agg.estimate(op.estimated_rows),
                vec![op],
            );
        }
        if let Some(predicate) = bound.having {
            op = exec.filter("Having", predicate, op);
        }
        if !bound.order.is_empty() {
            op = exec.sort(&bound.order, op);
        }
        Ok(exec.finish(op, &bound.projection, bound.columns, limit))
    }
}
