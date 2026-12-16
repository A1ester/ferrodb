use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

use super::catalog::{primary_key, record, version, Row, Scalar, Table};
use super::parser::{Expr, Select, SelectMode, Statement};
use super::plan::Plan;
use super::{Database, Operator, QueryResult};
use crate::btree::{BPlusTree, SecondaryTree};
use crate::storage::BufferPool;

impl Database {
    pub(super) fn evaluate(&mut self, statement: Statement) -> Result<QueryResult> {
        match statement {
            Statement::Begin => {
                self.begin()?;
                Ok(QueryResult::new("BEGIN", None))
            }
            Statement::Commit => {
                self.commit()?;
                Ok(QueryResult::new("COMMIT", None))
            }
            Statement::Rollback => {
                self.rollback()?;
                Ok(QueryResult::new("ROLLBACK", None))
            }
            Statement::Checkpoint => {
                self.checkpoint()?;
                Ok(QueryResult::new("CHECKPOINT", None))
            }
            Statement::Show => {
                let mut result = QueryResult::new("SHOW_TABLES", None);
                result.columns = vec!["table".into(), "rows".into()];
                result.rows = self
                    .catalog
                    .0
                    .values()
                    .map(|t| vec![json!(t.name), json!(t.rows)])
                    .collect();
                Ok(result)
            }
            Statement::Describe(name) => {
                let t = self.catalog.get(&name)?;
                let mut result = QueryResult::new("DESCRIBE", Some(&t.name));
                result.columns = vec![
                    "column".into(),
                    "type".into(),
                    "primary".into(),
                    "not_null".into(),
                ];
                result.rows = t
                    .columns
                    .iter()
                    .map(|c| {
                        vec![
                            json!(c.name),
                            json!(c.kind.name()),
                            json!(c.primary),
                            json!(c.not_null),
                        ]
                    })
                    .collect();
                Ok(result)
            }
            Statement::CreateIndex(name, table, columns) => self.create_index(name, table, columns),
            Statement::DropIndex(name) => self.drop_index(&name),
            Statement::Create(name, columns) => {
                let id = name.to_ascii_lowercase();
                ensure!(
                    !self.catalog.0.contains_key(&id),
                    "table already exists: {name}"
                );
                let key = primary_key(&columns)?;
                let tree = BPlusTree::create(&mut self.pool, self.order)?;
                let result = QueryResult::new("CREATE_TABLE", Some(&name));
                self.catalog.0.insert(
                    id,
                    Table {
                        name,
                        columns,
                        key,
                        root: tree.root,
                        order: self.order,
                        rows: 0,
                        indexes: Vec::new(),
                    },
                );
                Ok(result)
            }
            Statement::Drop(name) => {
                let table = self.catalog.get(&name)?;
                let result = QueryResult::new("DROP_TABLE", Some(&table.name));
                for idx in &table.indexes {
                    SecondaryTree::open(idx.root, table.order).destroy(&mut self.pool)?;
                }
                BPlusTree::open(table.root, table.order).destroy(&mut self.pool)?;
                self.catalog.0.remove(&name.to_ascii_lowercase());
                Ok(result)
            }
            Statement::Insert(name, rows) => {
                let table = self.catalog.get_mut(&name)?;
                let mut result = QueryResult::new("INSERT", Some(&table.name));
                let mut tree = BPlusTree::open(table.root, table.order);
                for row in rows {
                    let values = table.check_row(row)?;
                    let key = table.row_key(&values)?;
                    tree.insert(&mut self.pool, key, record(&values, self.writer)?)?;
                    if let Some(b) = &mut self.branch {
                        b.mark(&name, key, None);
                    }
                    table.maintain(&mut self.pool, None, Some(&values))?;
                    result.affected += 1;
                }
                table.rows = table
                    .rows
                    .checked_add(result.affected)
                    .context("row count overflow")?;
                table.root = tree.root;
                Ok(result)
            }
            Statement::Select(select) if select.is_relational() => self.relational(select),
            Statement::Select(select) => self.select(select),
            Statement::Update(name, assignments, filter) => {
                self.modify(&name, filter, Some(assignments))
            }
            Statement::Delete(name, filter) => self.modify(&name, filter, None),
        }
    }

    fn select(&mut self, select: Select) -> Result<QueryResult> {
        let table = self.catalog.get(&select.table)?;
        let projection: Vec<usize> = if select.columns.is_empty() {
            (0..table.columns.len()).collect()
        } else {
            select
                .columns
                .iter()
                .map(|name| table.index(name))
                .collect::<Result<_>>()?
        };
        let requested = select
            .order
            .map(|(name, desc)| table.index(&name).map(|i| (i, desc)))
            .transpose()?;
        let pk_order = requested == Some((table.key, false));
        let mut sort = requested.filter(|_| !pk_order);
        let budget = if sort.is_none() || select.limit == Some(0) {
            select.limit
        } else {
            None
        };
        let plan = Plan::ordered(table, select.filter, budget, pk_order)?;
        //Only a fully fixed secondary tuple is ordered by its PK suffix.
        if pk_order && plan.secondary.as_ref().is_some_and(|s| !s.ordered_by_pk) {
            sort = requested;
        }
        let mut result = QueryResult::for_plan(table, &plan);
        let mut metrics = Metrics::default();
        let mode = select.mode;
        result.kind = match mode {
            SelectMode::Query => "query",
            SelectMode::Explain => "explain",
            SelectMode::Analyze => "analyze",
        }
        .into();
        if mode != SelectMode::Explain && select.limit != Some(0) {
            let tree = BPlusTree::open(table.root, table.order);
            let visits = self.pool.page_visits();
            let start = Instant::now();
            let rows = scan(
                &mut self.pool,
                &tree,
                table,
                &plan,
                &mut metrics.scan,
                mode == SelectMode::Analyze,
            );
            let limit = select.limit.unwrap_or(usize::MAX);
            (metrics.output, metrics.project) = if let Some((column, desc)) = sort {
                let sorted = order_rows(rows, column, desc, select.limit)?;
                metrics.sort = start.elapsed();
                project(
                    sorted.into_iter().map(|rank| Ok(rank.row)),
                    &projection,
                    limit,
                    mode,
                    &mut result,
                )
            } else {
                project(rows, &projection, limit, mode, &mut result)
            }?;
            metrics.total = start.elapsed();
            metrics.pages = self.pool.page_visits() - visits;
            result.scanned_rows = metrics.scan.scanned;
        }
        let operator = metrics.operator(&plan, mode, sort.is_some(), select.limit);
        if mode == SelectMode::Query {
            result.columns = projection
                .iter()
                .enumerate()
                .map(|(k, &i)| {
                    select
                        .aliases
                        .get(k)
                        .and_then(Clone::clone)
                        .unwrap_or_else(|| table.columns[i].name.clone())
                })
                .collect();
        } else {
            result.columns = [
                "plan",
                "table",
                "estimated_rows",
                "estimated_cost",
                "access",
                "seq_cost",
                "index_cost",
            ]
            .map(String::from)
            .into();
            let access = match plan.intervals.as_deref() {
                None => "Full leaf scan".to_owned(),
                Some([]) => "Empty key range".to_owned(),
                Some([(lo, hi)]) if lo == hi => format!("Primary key lookup: {lo}"),
                Some(intervals) => format!("{} primary key range(s)", intervals.len()),
            };
            let mut row = vec![
                json!(plan.name()),
                json!(table.name),
                json!(operator.estimated_rows),
                json!(plan.cost),
                Value::String(plan.secondary.as_ref().map_or(access, |s| s.detail())),
                json!(plan.seq_cost),
                json!(plan.index_cost),
            ];
            if mode == SelectMode::Analyze {
                result.columns.extend(
                    ["actual_rows", "scanned_rows", "pages", "elapsed_us"].map(String::from),
                );
                row.extend([
                    json!(operator.actual_rows),
                    json!(metrics.scan.scanned),
                    json!(operator.pages),
                    json!(operator.elapsed_us),
                ]);
            }
            if let Some(cost) = plan.secondary_cost {
                result.columns.push("secondary_cost".into());
                row.push(json!(cost));
            }
            result.rows.push(row);
        }
        result.operator = Some(operator);
        Ok(result)
    }

    fn modify(
        &mut self,
        name: &str,
        filter: Option<Expr<String>>,
        changes: Option<Vec<(String, Scalar)>>,
    ) -> Result<QueryResult> {
        let table = self.catalog.get_mut(name)?;
        let plan = Plan::bind(table, filter, None)?;
        let mut result = QueryResult::for_plan(table, &plan);
        let mut assignments = Vec::new();
        let mut touched = HashSet::new();
        let delete = changes.is_none();
        for (name, value) in changes.unwrap_or_default() {
            let i = table.index(&name)?;
            ensure!(touched.insert(i), "duplicate assignment to column {name}");
            assignments.push((i, value.checked(&table.columns[i])?));
        }

        //Snapshot just keys before rebalancing so moving records cannot be visited twice.
        let mut tree = BPlusTree::open(table.root, table.order);
        let mut stats = ScanMetrics::default();
        let keys = scan(&mut self.pool, &tree, table, &plan, &mut stats, false)
            .map(|row| table.row_key(&row?))
            .collect::<Result<Vec<_>>>()?;
        result.scanned_rows = stats.scanned;
        ensure!(
            !touched.contains(&table.key) || keys.len() <= 1,
            "duplicate primary key: one key assigned to multiple rows"
        );
        for key in keys {
            let bytes = tree
                .get(&mut self.pool, key)?
                .context("missing row during mutation")?;
            let old = table.decode(key, &bytes)?;
            if let Some(b) = &mut self.branch {
                b.mark(name, key, Some(version(&bytes)?.0));
            }
            if delete {
                table.maintain(&mut self.pool, Some(&old), None)?;
                ensure!(tree.delete(&mut self.pool, key)?, "missing key {key}");
            } else {
                let mut row = old.clone();
                for (i, value) in &assignments {
                    row[*i] = value.clone();
                }
                let new_key = table.row_key(&row)?;
                let encoded = record(&row, self.writer)?;
                if key != new_key {
                    if let Some(b) = &mut self.branch {
                        b.mark(name, new_key, None);
                    }
                }
                table.maintain(&mut self.pool, Some(&old), Some(&row))?;
                if key == new_key {
                    tree.update(&mut self.pool, key, encoded)?;
                } else {
                    tree.insert(&mut self.pool, new_key, encoded)?;
                    ensure!(tree.delete(&mut self.pool, key)?, "missing key {key}");
                }
            }
            result.affected += 1;
        }
        if delete {
            table.rows = table
                .rows
                .checked_sub(result.affected)
                .context("invalid catalog row count")?;
        }
        table.root = tree.root;
        Ok(result)
    }
}

impl QueryResult {
    fn for_plan(table: &Table, plan: &Plan) -> Self {
        let mut result = Self::new(plan.name(), Some(&table.name));
        result.estimated_cost = plan.cost;
        result
    }
}

#[derive(Default)]
struct ScanMetrics {
    scanned: usize,
    matched: usize,
    read: Duration,
    filter: Duration,
}

#[derive(Default)]
struct Metrics {
    scan: ScanMetrics,
    sort: Duration,
    project: Duration,
    total: Duration,
    output: usize,
    pages: u64,
}

impl Metrics {
    fn node(
        &self,
        mode: SelectMode,
        name: &str,
        estimated_rows: usize,
        actual: usize,
        elapsed: Duration,
        child: Option<Operator>,
    ) -> Operator {
        let executed = mode != SelectMode::Explain;
        Operator {
            name: name.into(),
            details: None,
            estimated_rows,
            actual_rows: executed.then_some(actual),
            pages: executed.then_some(self.pages),
            elapsed_us: (mode == SelectMode::Analyze).then_some(elapsed.as_secs_f64() * 1e6),
            children: child.into_iter().collect(),
        }
    }

    fn input(&self, plan: &Plan, mode: SelectMode) -> Operator {
        let mut op = self.node(
            mode,
            plan.name(),
            plan.estimated_rows,
            self.scan.scanned,
            self.scan.read,
            None,
        );
        op.details = plan.secondary.as_ref().map(|s| s.detail());
        let elapsed = self.scan.read + self.scan.filter;
        if plan.has_filter() {
            op = self.node(
                mode,
                "Filter",
                plan.filtered_rows,
                self.scan.matched,
                elapsed,
                Some(op),
            );
        }
        op
    }

    fn operator(
        &self,
        plan: &Plan,
        mode: SelectMode,
        sort: bool,
        limit: Option<usize>,
    ) -> Operator {
        let mut op = self.input(plan, mode);
        let mut elapsed = self.scan.read + self.scan.filter;
        let output = plan.filtered_rows.min(limit.unwrap_or(usize::MAX));
        if sort {
            elapsed = self.sort;
            let name = if limit.is_some() { "Top-N" } else { "Sort" };
            op = self.node(mode, name, output, self.output, elapsed, Some(op));
        }
        let project = if limit.is_some() {
            elapsed + self.project
        } else {
            self.total
        };
        op = self.node(mode, "Project", output, self.output, project, Some(op));
        if limit.is_some() {
            op = self.node(mode, "Limit", output, self.output, self.total, Some(op));
        }
        op
    }
}

//Only ANALYZE pays for per-row clocks. Filter is a pull adapter, so Take can
//stop it before loading the next leaf, overflow chain or disjoint interval.
fn scan<'a>(
    pool: &'a mut BufferPool,
    tree: &'a BPlusTree,
    table: &'a Table,
    plan: &'a Plan,
    stats: &'a mut ScanMetrics,
    timed: bool,
) -> impl Iterator<Item = Result<Row>> + 'a {
    let ranges = plan.intervals.as_deref().unwrap_or(&[(i64::MIN, i64::MAX)]);
    let mut cursor: Box<dyn Iterator<Item = Result<Row>> + 'a> =
        if let Some(access) = &plan.secondary {
            let secondary = SecondaryTree::open(access.root, table.order);
            Box::new(secondary.cursor(
                pool,
                &access.low,
                access.high.as_deref(),
                move |pages, key| {
                    let bytes = tree.get(pages, key)?.context("dangling secondary index")?;
                    table.decode(key, &bytes)
                },
            ))
        } else {
            Box::new(tree.ranges(pool, ranges.iter().copied()).map(move |item| {
                let (key, bytes) = item?;
                table.decode(key, &bytes)
            }))
        };
    std::iter::from_fn(move || loop {
        let start = timed.then(Instant::now);
        let next = cursor.next();
        if let Some(start) = start {
            stats.read += start.elapsed();
        }
        let row = match next? {
            Ok(row) => row,
            Err(e) => return Some(Err(e)),
        };
        stats.scanned += 1;
        if plan.has_filter() {
            let start = timed.then(Instant::now);
            let matched = plan.matches(&row);
            if let Some(start) = start {
                stats.filter += start.elapsed();
            }
            if !matched {
                continue;
            }
        }
        stats.matched += 1;
        return Some(Ok(row));
    })
}

//Relational operators consume the same access paths and residual predicates.
pub(super) fn read_input(
    pool: &mut BufferPool,
    table: &Table,
    plan: &Plan,
    mode: SelectMode,
) -> Result<(Vec<Row>, Operator, usize)> {
    let mut metrics = Metrics::default();
    let mut rows = vec![];
    if mode != SelectMode::Explain {
        let before = pool.page_visits();
        let tree = BPlusTree::open(table.root, table.order);
        rows = scan(
            pool,
            &tree,
            table,
            plan,
            &mut metrics.scan,
            mode == SelectMode::Analyze,
        )
        .collect::<Result<_>>()?;
        metrics.pages = pool.page_visits() - before;
    }
    let mut input = metrics.input(plan, mode);
    if input.details.is_none() {
        input.details = Some(table.name.clone());
    }
    Ok((rows, input, metrics.scan.scanned))
}

fn project(
    rows: impl Iterator<Item = Result<Row>>,
    columns: &[usize],
    limit: usize,
    mode: SelectMode,
    result: &mut QueryResult,
) -> Result<(usize, Duration)> {
    let mut count = 0;
    let mut elapsed = Duration::ZERO;
    for row in rows.take(limit) {
        let row = row?;
        let start = (mode == SelectMode::Analyze).then(Instant::now);
        let projected: Vec<Value> = columns.iter().map(|&i| row[i].to_json()).collect();
        if let Some(start) = start {
            //Consume the projected values without retaining a full ANALYZE result.
            std::hint::black_box(projected);
            elapsed += start.elapsed();
        } else {
            result.rows.push(projected);
        }
        count += 1;
    }
    Ok((count, elapsed))
}

//Rows in one ranking all use the same bound column and direction. Input
//position preserves the chosen access order for equal sort keys.
struct Ranked {
    row: Row,
    column: usize,
    descending: bool,
    position: usize,
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        let cmp = self.row[self.column].compare(&other.row[other.column]);
        let directed = if self.descending { cmp.reverse() } else { cmp };
        directed.then_with(|| self.position.cmp(&other.position))
    }
}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Ranked {}

fn order_rows(
    rows: impl Iterator<Item = Result<Row>>,
    column: usize,
    descending: bool,
    limit: Option<usize>,
) -> Result<Vec<Ranked>> {
    let ranked = rows.enumerate().map(|(position, row)| {
        row.map(|row| Ranked {
            row,
            column,
            descending,
            position,
        })
    });
    if let Some(n) = limit {
        let mut top = BinaryHeap::new();
        for item in ranked {
            let item = item?;
            if top.len() < n {
                top.push(item);
            } else if let Some(mut worst) = top.peek_mut() {
                if item < *worst {
                    *worst = item;
                }
            }
        }
        Ok(top.into_sorted_vec())
    } else {
        let mut all = ranked.collect::<Result<Vec<_>>>()?;
        all.sort_unstable();
        Ok(all)
    }
}
