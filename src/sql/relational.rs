//! Multi-input and grouped execution. Base scans share the single-table
//! planner and cursor. Blocking operators consume their inputs in sequence.
mod aggregate;
mod bind;
mod join;
mod reorder;

use super::spill::{sort_rows, Rows};
use crate::btree::BPlusTree;
use std::mem::take;
use std::time::Instant;

use anyhow::Result;
use serde_json::json;

use super::executor::{scan, Metrics};
use super::parser::{Expr, Select, SelectMode};
use super::{Database, Operator, QueryResult};
use crate::storage::BufferPool;
use bind::Input;

struct Execution {
    mode: SelectMode,
    start: Instant,
    rows: Rows,
    budget: usize,
    result: QueryResult,
}

impl Execution {
    fn input(&mut self, pool: &mut BufferPool, input: &Input<'_>) -> Result<(Rows, Operator)> {
        let mut metrics = Metrics::default();
        let mut rows = Rows::default();
        let table = input.table;
        let plan = &input.plan;
        if self.mode != SelectMode::Explain {
            let before = pool.page_visits();
            let tree = BPlusTree::open(table.root, table.order);
            for item in scan(
                pool,
                &tree,
                table,
                plan,
                &mut metrics.scan,
                self.mode == SelectMode::Analyze,
            ) {
                rows.push(item?, self.budget / 8, &mut self.result)?;
            }
            metrics.pages = pool.page_visits() - before;
        }
        let mut node = metrics.input(plan, self.mode);
        let source = if input.alias.eq_ignore_ascii_case(&table.name) {
            table.name.clone()
        } else {
            format!("{} AS {}", table.name, input.alias)
        };
        node.details = Some(match node.details {
            Some(detail) => format!("{source} • {detail}"),
            None => source,
        });
        self.result.estimated_cost += plan.cost;
        self.result.scanned_rows += metrics.scan.scanned;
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
            actual_rows: executed.then_some(self.rows.count),
            pages: executed.then(|| children.iter().filter_map(|op| op.pages).sum()),
            elapsed_us: (self.mode == SelectMode::Analyze)
                .then(|| self.start.elapsed().as_secs_f64() * 1e6),
            children,
        }
    }

    fn filter(&mut self, name: &str, predicate: Expr<usize>, child: Operator) -> Result<Operator> {
        self.result.estimated_cost += child.estimated_rows as f64;
        for item in take(&mut self.rows).stream()? {
            let row = item?;
            if predicate.matches(&row) {
                self.rows.push(row, self.budget / 8, &mut self.result)?;
            }
        }
        Ok(self.node(name, None, child.estimated_rows.div_ceil(3), vec![child]))
    }

    fn sort(&mut self, order: &[(usize, bool)], child: Operator) -> Result<Operator> {
        let n = child.estimated_rows;
        self.result.estimated_cost += n as f64 * (n.max(1) as f64).log2();
        let previous = self.result.spill_bytes;
        self.rows = sort_rows(
            take(&mut self.rows).stream()?,
            order,
            None,
            self.budget / 2,
            &mut self.result,
        )?;
        let detail = (self.result.spill_bytes > previous).then(|| "External merge".to_owned());
        Ok(self.node("Sort", detail, n, vec![child]))
    }

    fn finish(
        mut self,
        mut op: Operator,
        projection: &[usize],
        columns: Vec<String>,
        limit: Option<usize>,
    ) -> Result<QueryResult> {
        if let Some(n) = limit {
            self.rows.count = self.rows.count.min(n);
            op = self.node(
                "Limit",
                Some(n.to_string()),
                op.estimated_rows.min(n),
                vec![op],
            );
        }
        let output = take(&mut self.rows);
        self.rows.count = output.count;
        for item in output.stream()? {
            let row = item?;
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
        Ok(self.result)
    }
}

impl Database {
    pub(super) fn relational(&mut self, select: Select) -> Result<QueryResult> {
        let mode = select.mode;
        let limit = select.limit;
        let mut bound = bind::bind(&self.catalog, select)?;
        let logical_base = bound.base.table.name.clone();
        reorder::optimize(&mut bound);
        let mut exec = Execution {
            mode,
            start: Instant::now(),
            rows: Rows::default(),
            budget: self.work_mem,
            result: QueryResult::new(bound.base.plan.name(), Some(&logical_base)),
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
            let mut details = join.details(
                op.actual_rows.unwrap_or(op.estimated_rows),
                child.actual_rows.unwrap_or(child.estimated_rows),
            );
            if mode != SelectMode::Explain {
                let previous = exec.result.spill_bytes;
                exec.rows = join.run(take(&mut exec.rows), right, exec.budget, &mut exec.result)?;
                if exec.result.spill_bytes > previous {
                    details.push_str(" • disk spill");
                }
            }
            op = exec.node(join.name(), Some(details), estimated, vec![op, child]);
        }
        if let Some(predicate) = bound.filter {
            op = exec.filter("Filter", predicate, op)?;
        }
        if let Some(agg) = bound.aggregate {
            exec.result.estimated_cost += op.estimated_rows as f64;
            let mut details = agg.details();
            if mode != SelectMode::Explain {
                let previous = exec.result.spill_bytes;
                exec.rows = agg.run(take(&mut exec.rows), exec.budget, &mut exec.result)?;
                if exec.result.spill_bytes > previous {
                    details.push_str(" • disk spill");
                }
            }
            op = exec.node(
                "Aggregate",
                Some(details),
                agg.estimate(op.estimated_rows),
                vec![op],
            );
        }
        if let Some(predicate) = bound.having {
            op = exec.filter("Having", predicate, op)?;
        }
        if !bound.order.is_empty() {
            op = exec.sort(&bound.order, op)?;
        }
        exec.finish(op, &bound.projection, bound.columns, limit)
    }
}
