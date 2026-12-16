//! A typed SQL front end over a page-backed primary-key index per table.
//!
//! Scripts parse before executing. Each write outside BEGIN commits on its
//! own. Any SQL error aborts the active transaction, leaving prior commits
//! intact. A checkpoint transfers durable changes to the main file.

mod catalog;
mod ddl;
mod executor;
mod expr;
mod index;
mod lexer;
mod mvcc;
mod spill;
mod statistics;
mod vacuum;
pub use mvcc::{Engine, Session};
mod parser;
mod plan;
mod predicate;
mod relational;

use std::path::Path;
use std::time::Instant;

use anyhow::{ensure, Result};
use serde::Serialize;
use serde_json::{json, Value as Json};

use crate::btree::BPlusTree;
use crate::storage::BufferPool;
use catalog::Catalog;
pub use catalog::Scalar;
pub use catalog::Scalar as Value;
use parser::Statement;

/// A node's measured time and logical page visits include its descendants.
/// The three runtime fields are absent (JSON null) for a dry EXPLAIN.
#[derive(Debug, Serialize)]
pub struct Operator {
    pub name: String,
    pub details: Option<String>,
    pub estimated_rows: usize,
    pub actual_rows: Option<usize>,
    pub pages: Option<u64>,
    pub elapsed_us: Option<f64>,
    pub children: Vec<Operator>,
}

/// One statement's output. Page reads count engine reads on cache misses,
/// while visited_pages identifies the pages reached even on cache hits.
#[derive(Debug, Default, Serialize)]
pub struct QueryResult {
    pub kind: String,
    pub operator: Option<Operator>,
    pub visited_pages: Vec<u32>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Json>>,
    pub affected: usize,
    pub elapsed_us: u64,
    pub elapsed_ms: f64,
    pub plan: String,
    pub scanned_rows: usize,
    pub spill_bytes: u64,
    pub spill_files: usize,
    pub page_reads: u64,
    pub estimated_cost: f64,
    pub table: Option<String>,
}

impl QueryResult {
    fn new(plan: &str, table: Option<&str>) -> Self {
        Self {
            kind: "command".into(),
            plan: plan.to_owned(),
            table: table.map(str::to_owned),
            ..Self::default()
        }
    }
}

///Statement-local rows exposed only to read-only projection and filtering.
pub(crate) struct VirtualRelation {
    pub name: String,
    pub fields: Vec<String>,
    pub rows: Vec<Vec<Scalar>>,
}

pub struct Database {
    pub pool: BufferPool,
    catalog: Catalog,
    transaction_catalog: Option<Catalog>,
    catalog_dirty: bool,
    order: usize,
    branch: Option<mvcc::Workspace>,
    writer: u64,
    work_mem: usize,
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
            transaction_catalog: None,
            catalog_dirty: false,
            order,
            branch: None,
            writer: 0,
            work_mem: 8 * 1024 * 1024,
        })
    }

    ///Per-operator workspace in bytes. Final client output is separate.
    pub fn set_work_mem(&mut self, bytes: usize) -> Result<()> {
        ensure!(bytes > 0, "work memory must be positive");
        self.work_mem = bytes;
        Ok(())
    }
    pub fn work_mem(&self) -> usize {
        self.work_mem
    }

    pub fn schema(&self) -> Json {
        Json::Array(
            self.catalog
                .0
                .values()
                .map(|table| json!({"name":table.name,"rows":table.rows,"order":table.order,"columns":table.columns,
                    "defaults":table.rules.defaults.iter().map(|(name,v)|(name.clone(),v.to_json())).collect::<serde_json::Map<_,_>>(),
                    "statistics":table.stats.as_ref().map(|s| s.json(table)),
                    "foreign_keys":table.rules.foreign,"checks":table.rules.checks.len(),
                    "indexes": table.indexes.iter().map(|idx|json!({"name":idx.name,"root":idx.root.0,"unique":table.unique(&idx.name),
                        "columns":idx.columns.iter().map(|&i| &table.columns[i].name).collect::<Vec<_>>()})).collect::<Vec<_>>() }))
                .collect(),
        )
    }

    pub fn inspect(&mut self, table: &str) -> Result<Json> {
        let t = self.catalog.get(table)?;
        BPlusTree::open(t.root, t.order).inspect(&mut self.pool)
    }

    ///Suggest a key for an INSERT template without moving any cache frames.
    pub fn next_key(&mut self, table: &str) -> Result<i64> {
        let t = self.catalog.get(table)?;
        BPlusTree::open(t.root, t.order)
            .max_key(&mut self.pool)?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| {
                anyhow::anyhow!("maximum INT key reached, choose an unused key manually")
            })
    }

    pub fn in_transaction(&self) -> bool {
        self.transaction_catalog.is_some()
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        ensure!(
            !self.in_transaction(),
            "cannot checkpoint inside a transaction"
        );
        if let Some(branch) = &self.branch {
            return branch.engine.checkpoint();
        }
        self.pool.checkpoint()
    }

    /// Parse and execute exactly one statement, with an optional semicolon.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        let start = Instant::now();
        self.guarded(|db| {
            let mut parsed = parser::parse(sql)?;
            ensure!(
                parsed.len() == 1,
                "expected one statement; use execute_batch for a script"
            );
            db.run(parsed.remove(0), start)
        })
    }

    /// Execute a semicolon-delimited script. Per-statement times exclude the
    /// shared parse pass.
    pub fn execute_batch(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        self.guarded(|db| {
            parser::parse(sql)?
                .into_iter()
                .map(|statement| db.run(statement, Instant::now()))
                .collect()
        })
    }

    //Handle parser, binder, executor and pre-commit failures through the same
    //abort path. A faulted pool must never be asked to publish or undo again.
    fn guarded<T>(&mut self, execute: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = execute(self);
        if let Err(error) = &result {
            if let Some(previous) = self.transaction_catalog.take() {
                self.catalog = previous;
                self.catalog_dirty = false;
                if self.pool.in_transaction() && !self.pool.is_faulted() {
                    if let Err(rollback) = self.pool.rollback() {
                        anyhow::bail!("{error}; rollback failed: {rollback}");
                    }
                }
            }
        }
        result
    }

    fn run(&mut self, statement: Statement, start: Instant) -> Result<QueryResult> {
        ensure!(
            !self.pool.is_faulted(),
            "database is faulted, reopen it to recover"
        );
        if !self.in_transaction() {
            self.renew()?;
        }
        let before = self.pool.disk_reads();
        self.pool.start_trace();
        let outcome = self.dispatch(statement);
        let visited_pages = self.pool.finish_trace();
        let mut result = outcome?;
        result.visited_pages = visited_pages;
        result.page_reads = self.pool.disk_reads().saturating_sub(before);
        let elapsed = start.elapsed();
        result.elapsed_us = elapsed.as_micros() as u64;
        result.elapsed_ms = elapsed.as_secs_f64() * 1000.0;
        Ok(result)
    }

    fn dispatch(&mut self, statement: Statement) -> Result<QueryResult> {
        let writing = statement.writes();
        let implicit = writing && !self.in_transaction();
        if implicit {
            self.begin()?;
        }
        let changes_schema = match &statement {
            Statement::Ddl(c) => c.schema_change(),
            Statement::Insert(..)
            | Statement::Delete(..)
            | Statement::Update(..)
            | Statement::Extended(..) => false,
            _ => writing,
        };
        if changes_schema {
            if let Some(ws) = &mut self.branch {
                ws.ddl = true;
            }
        }
        let result = self.evaluate(statement)?;
        if writing {
            self.validate_constraints()?;
        }
        self.catalog_dirty |= writing;
        if implicit {
            self.commit()?;
        }
        Ok(result)
    }

    fn begin(&mut self) -> Result<()> {
        ensure!(!self.in_transaction(), "transaction already active");
        self.writer = match &self.branch {
            Some(ws) => ws.id,
            None => self
                .catalog
                .1
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("transaction IDs exhausted"))?,
        };
        self.pool.begin()?;
        self.transaction_catalog = Some(self.catalog.clone());
        self.catalog_dirty = false;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        ensure!(self.in_transaction(), "no active transaction");
        if self.branch.is_some() {
            return self.publish_branch();
        }
        if self.catalog_dirty {
            self.catalog.1 = self.catalog.1.max(self.writer);
            self.pool.save_catalog(&self.catalog.bytes()?)?;
        }
        self.pool.commit()?;
        self.transaction_catalog = None;
        self.catalog_dirty = false;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        self.catalog = self
            .transaction_catalog
            .take()
            .ok_or_else(|| anyhow::anyhow!("no active transaction"))?;
        self.catalog_dirty = false;
        self.pool.rollback()?;
        self.end_view();
        Ok(())
    }
}
