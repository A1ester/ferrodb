//! A typed SQL front end over a page-backed primary-key index per table.
//!
//! Each write is atomic. Parsing a batch checks the full syntax before the
//! first statement runs. Runtime failures leave earlier statements committed.
//! Use Database::checkpoint to make pending changes durable.

mod catalog;
mod executor;
mod lexer;
mod parser;
mod plan;

use std::path::Path;
use std::time::Instant;

use anyhow::{ensure, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::btree::BPlusTree;
use crate::storage::BufferPool;
use catalog::{encode, Catalog};
use parser::Statement;

/// One statement's output. Page reads count physical reads, so a cached
/// lookup can legitimately report zero. Scanned rows include filtered rows.
#[derive(Debug, Default, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub affected: usize,
    pub elapsed_us: u64,
    pub elapsed_ms: f64,
    pub plan: String,
    pub scanned_rows: usize,
    pub page_reads: u64,
    pub estimated_cost: f64,
    pub table: Option<String>,
}

impl QueryResult {
    fn new(plan: &str, table: Option<&str>) -> Self {
        Self {
            plan: plan.to_owned(),
            table: table.map(str::to_owned),
            ..Self::default()
        }
    }
}

pub struct Database {
    pub pool: BufferPool,
    catalog: Catalog,
    order: usize,
}

impl Database {
    /// The supplied B+ tree order only affects newly created tables.
    pub fn open(path: impl AsRef<Path>, capacity: usize, order: usize) -> Result<Self> {
        ensure!(
            (4..=128).contains(&order),
            "B+ tree order must be in 4..=128"
        );
        let mut pool = BufferPool::open(path, capacity)?;
        let catalog = Catalog::load(&mut pool)?;
        Ok(Self {
            pool,
            catalog,
            order,
        })
    }

    pub fn schema(&self) -> Value {
        Value::Array(
            self.catalog
                .0
                .values()
                .map(|table| json!({"name":table.name,"rows":table.rows,"columns":table.columns}))
                .collect(),
        )
    }

    pub fn inspect(&mut self, table: &str) -> Result<Value> {
        let t = self.catalog.get(table)?;
        BPlusTree::open(t.root, t.order).inspect(&mut self.pool)
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        self.pool.checkpoint()
    }

    /// Parse and execute exactly one statement, with an optional semicolon.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        let mut parsed = parser::parse(sql)?;
        ensure!(
            parsed.len() == 1,
            "expected one statement; use execute_batch for a script"
        );
        self.run(parsed.remove(0), start)
    }

    /// Execute a semicolon-delimited script. Per-statement times exclude the
    /// shared parse pass.
    pub fn execute_batch(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        parser::parse(sql)?
            .into_iter()
            .map(|statement| self.run(statement, Instant::now()))
            .collect()
    }

    fn run(&mut self, statement: Statement, start: Instant) -> Result<QueryResult> {
        let before = self.pool.disk_reads();
        let mut result = if statement.writes() {
            self.write(statement)?
        } else {
            self.evaluate(statement)?
        };
        result.page_reads = self.pool.disk_reads().saturating_sub(before);
        let elapsed = start.elapsed();
        result.elapsed_us = elapsed.as_micros() as u64;
        result.elapsed_ms = elapsed.as_secs_f64() * 1000.0;
        Ok(result)
    }

    fn write(&mut self, statement: Statement) -> Result<QueryResult> {
        let previous = self.catalog.clone();
        self.pool.begin()?;
        let result = self.evaluate(statement).and_then(|result| {
            self.pool.save_catalog(&encode(&self.catalog)?)?;
            self.pool.commit()?;
            Ok(result)
        });
        if let Err(error) = &result {
            self.catalog = previous;
            if let Err(rollback) = self.pool.rollback() {
                anyhow::bail!("{error}; rollback failed: {rollback}");
            }
        }
        result
    }
}
