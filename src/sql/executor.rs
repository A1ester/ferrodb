use std::collections::HashSet;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

use super::catalog::{encode, primary_key, Row, Scalar, Table};
use super::parser::{Expr, Select, Statement};
use super::plan::Plan;
use super::{Database, QueryResult};
use crate::btree::BPlusTree;
use crate::storage::BufferPool;

impl Database {
    pub(super) fn evaluate(&mut self, statement: Statement) -> Result<QueryResult> {
        match statement {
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
                result.columns = vec!["column".into(), "type".into(), "primary".into()];
                result.rows = t
                    .columns
                    .iter()
                    .map(|c| vec![json!(c.name), json!(c.kind.name()), json!(c.primary)])
                    .collect();
                Ok(result)
            }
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
                    },
                );
                Ok(result)
            }
            Statement::Drop(name) => {
                let table = self.catalog.get(&name)?;
                let result = QueryResult::new("DROP_TABLE", Some(&table.name));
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
                    tree.insert(&mut self.pool, table.row_key(&values)?, encode(&values)?)?;
                    result.affected += 1;
                }
                table.rows = table
                    .rows
                    .checked_add(result.affected)
                    .context("row count overflow")?;
                table.root = tree.root;
                Ok(result)
            }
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
        let sort = select
            .order
            .map(|(name, desc)| table.index(&name).map(|i| (i, desc)))
            .transpose()?;
        let plan = Plan::bind(table, select.filter)?;
        let mut result = QueryResult::for_plan(table, &plan);
        if select.explain {
            result.columns = [
                "plan",
                "table",
                "estimated_rows",
                "estimated_cost",
                "access",
            ]
            .map(String::from)
            .into();
            let access = match plan.intervals.as_deref() {
                None => "Full leaf scan".to_owned(),
                Some([]) => "Empty key range".to_owned(),
                Some([(lo, hi)]) if lo == hi => format!("Primary key lookup: {lo}"),
                Some(intervals) => format!("{} primary key range(s)", intervals.len()),
            };
            result.rows = vec![vec![
                json!(plan.name()),
                json!(table.name),
                json!(plan.estimated_rows),
                json!(plan.cost),
                Value::String(access),
            ]];
            return Ok(result);
        }
        result.columns = projection
            .iter()
            .map(|i| table.columns[*i].name.clone())
            .collect();
        if select.limit == Some(0) {
            return Ok(result);
        }
        let mut rows = scan(&mut self.pool, table, &plan, &mut result)?;
        if let Some((column, desc)) = sort {
            rows.sort_by(|a, b| {
                let cmp = a[column].compare(&b[column]);
                if desc {
                    cmp.reverse()
                } else {
                    cmp
                }
            });
        }
        rows.truncate(select.limit.unwrap_or(rows.len()));
        result.rows = rows
            .into_iter()
            .map(|row| projection.iter().map(|i| row[*i].to_json()).collect())
            .collect();
        Ok(result)
    }

    fn modify(
        &mut self,
        name: &str,
        filter: Option<Expr<String>>,
        changes: Option<Vec<(String, Scalar)>>,
    ) -> Result<QueryResult> {
        let table = self.catalog.get_mut(name)?;
        let plan = Plan::bind(table, filter)?;
        let mut result = QueryResult::for_plan(table, &plan);
        let mut assignments = Vec::new();
        let mut touched = HashSet::new();
        let delete = changes.is_none();
        for (name, value) in changes.unwrap_or_default() {
            let i = table.index(&name)?;
            ensure!(touched.insert(i), "duplicate assignment to column {name}");
            assignments.push((i, value.coerce(&table.columns[i])?));
        }

        //Collect matches before changing the tree. Rebalancing or moving a
        //primary key must not cause a row to be visited twice.
        let matches = scan(&mut self.pool, table, &plan, &mut result)?;
        ensure!(
            !touched.contains(&table.key) || matches.len() <= 1,
            "duplicate primary key: one key assigned to multiple rows"
        );
        let mut tree = BPlusTree::open(table.root, table.order);
        for mut row in matches {
            let key = table.row_key(&row)?;
            if delete {
                ensure!(tree.delete(&mut self.pool, key)?, "missing key {key}");
            } else {
                for (i, value) in &assignments {
                    row[*i] = value.clone();
                }
                let new_key = table.row_key(&row)?;
                let encoded = encode(&row)?;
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

fn scan(
    pool: &mut BufferPool,
    table: &Table,
    plan: &Plan,
    result: &mut QueryResult,
) -> Result<Vec<Row>> {
    let tree = BPlusTree::open(table.root, table.order);
    let mut matches = Vec::new();
    let mut visit = |key, bytes: Vec<u8>| -> Result<()> {
        result.scanned_rows += 1;
        let row = table.decode(key, &bytes)?;
        if plan.matches(&row) {
            matches.push(row);
        }
        Ok(())
    };
    if let Some(intervals) = &plan.intervals {
        for &(low, high) in intervals {
            if low == high {
                if let Some(data) = tree.get(pool, low)? {
                    visit(low, data)?;
                }
            } else {
                for (key, data) in tree.range_scan(pool, Some(low), Some(high))? {
                    visit(key, data)?;
                }
            }
        }
    } else {
        for (key, data) in tree.range_scan(pool, None, None)? {
            visit(key, data)?;
        }
    }
    Ok(matches)
}
