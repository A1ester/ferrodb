//! Constraint metadata and transactional ALTER TABLE. All data changes pass
//! through the normal clustered rows, secondary indexes and WAL.
mod parse;
use super::catalog::{primary_key, record, Catalog, Column, ForeignKey, Row, Scalar, Table};
use super::{lexer::Token, parser::Statement, Database, QueryResult};
use crate::btree::{key, BPlusTree, SecondaryTree};
use crate::storage::BufferPool;
use anyhow::{ensure, Context, Result};
pub(super) use parse::parse;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Default)]
struct Spec {
    columns: Vec<Column>,
    defaults: BTreeMap<String, Scalar>,
    unique: Vec<Vec<String>>,
    checks: Vec<Vec<Token>>,
    foreign: Vec<ForeignKey>,
}

#[derive(Debug)]
enum Action {
    Create(String, Spec),
    Unique(String, String, Vec<String>),
    Insert(String, Option<Vec<String>>, Vec<Vec<Option<Scalar>>>),
    Add(String, Spec),
    Drop(String, String),
    Rename(String, Option<String>, String),
}

#[derive(Debug)]
pub(super) struct Command(Action);

impl Command {
    pub fn schema_change(&self) -> bool {
        !matches!(self.0, Action::Insert(..))
    }
}

fn offsets(table: &Table, names: &[String]) -> Result<Vec<usize>> {
    let mut seen = HashSet::new();
    names
        .iter()
        .map(|n| {
            let i = table.index(n)?;
            ensure!(seen.insert(i), "duplicate column {n}");
            Ok(i)
        })
        .collect()
}

//Streaming the read side in bounded batches releases the mutable pool borrow
//between batches so parent-index lookups and table rewrites can use one frame.
fn visit_rows(
    table: &Table,
    pool: &mut BufferPool,
    mut visit: impl FnMut(&mut BufferPool, Row) -> Result<()>,
) -> Result<()> {
    let tree = BPlusTree::open(table.root, table.order);
    let mut next = Some(i64::MIN);
    while let Some(start) = next.take() {
        let mut batch = Vec::new();
        let mut bytes = 0;
        for item in tree.cursor(pool, Some(start), None).take(256) {
            let (k, data) = item?;
            bytes += data.len();
            batch.push(table.decode(k, &data)?);
            next = k.checked_add(1);
            if bytes >= 1 << 20 {
                break;
            }
        }
        for row in batch {
            visit(pool, row)?;
        }
    }
    Ok(())
}

enum Target {
    Primary(BPlusTree),
    Unique(SecondaryTree),
}
struct Reference {
    source: Vec<usize>,
    target: Target,
}

impl Reference {
    fn bind(catalog: &Catalog, table: &Table, fk: &ForeignKey) -> Result<Self> {
        let parent = catalog
            .get(&fk.parent)
            .context("FOREIGN KEY parent missing")?;
        let source = offsets(table, &fk.columns)?;
        let targets = if fk.targets.is_empty() {
            vec![parent.key]
        } else {
            offsets(parent, &fk.targets)?
        };
        ensure!(
            source.len() == targets.len(),
            "FOREIGN KEY column count mismatch"
        );
        for (&a, &b) in source.iter().zip(&targets) {
            ensure!(
                table.columns[a].kind == parent.columns[b].kind,
                "FOREIGN KEY column type mismatch"
            );
        }
        let target = if targets == [parent.key] {
            Target::Primary(BPlusTree::open(parent.root, parent.order))
        } else {
            let idx = parent
                .indexes
                .iter()
                .find(|idx| idx.columns == targets && parent.unique(&idx.name))
                .context("FOREIGN KEY requires a PRIMARY KEY or UNIQUE parent")?;
            Target::Unique(SecondaryTree::open(idx.root, parent.order))
        };
        Ok(Self { source, target })
    }

    fn check(&self, pool: &mut BufferPool, row: &Row) -> Result<()> {
        //MATCH SIMPLE exempts a child key if any component is NULL.
        if self.source.iter().any(|&i| row[i] == Scalar::Null) {
            return Ok(());
        }
        let found = match &self.target {
            Target::Primary(tree) => {
                let Scalar::Int(id) = row[self.source[0]] else {
                    anyhow::bail!("invalid FOREIGN KEY type")
                };
                tree.get(pool, id)?.is_some()
            }
            Target::Unique(tree) => {
                let tuple = self
                    .source
                    .iter()
                    .map(|&i| row[i].clone())
                    .collect::<Vec<_>>();
                let low = key::encode(&tuple);
                !tree
                    .scan(pool, &low, key::successor(&low).as_deref(), 1)?
                    .is_empty()
            }
        };
        ensure!(found, "FOREIGN KEY constraint failed");
        Ok(())
    }
}

impl Catalog {
    pub(super) fn validate_rules(&self) -> Result<()> {
        for table in self.0.values() {
            for (name, value) in &table.rules.defaults {
                let column = &table.columns[table.index(name)?];
                value.clone().coerce(column)?;
            }
            for name in table.rules.unique.keys() {
                ensure!(
                    table
                        .indexes
                        .iter()
                        .any(|idx| idx.name.eq_ignore_ascii_case(name)),
                    "missing UNIQUE index {name}"
                );
            }
            table.check_predicates(&[])?;
            for fk in &table.rules.foreign {
                Reference::bind(self, table, fk)?;
            }
        }
        Ok(())
    }
}

impl Database {
    //Run after each complete statement and again after merging concurrent
    //disjoint writes. The final image permits forward references in a batch.
    pub(super) fn validate_constraints(&mut self) -> Result<()> {
        for table in self
            .catalog
            .0
            .values()
            .filter(|t| !t.rules.foreign.is_empty())
        {
            let references = table
                .rules
                .foreign
                .iter()
                .map(|fk| Reference::bind(&self.catalog, table, fk))
                .collect::<Result<Vec<_>>>()?;
            visit_rows(table, &mut self.pool, |pool, row| {
                for r in &references {
                    r.check(pool, &row)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn ddl(&mut self, cmd: Command) -> Result<QueryResult> {
        match cmd.0 {
            Action::Create(name, mut spec) => {
                let result = self.evaluate(Statement::Create(
                    name.clone(),
                    std::mem::take(&mut spec.columns),
                ))?;
                self.install_rules(&name, spec)?;
                Ok(result)
            }
            Action::Insert(name, columns, rows) => {
                let table = self.catalog.get(&name)?;
                let indexes = match columns {
                    Some(names) => offsets(table, &names)?,
                    None => (0..table.columns.len()).collect(),
                };
                let defaults = table
                    .columns
                    .iter()
                    .map(|col| {
                        table
                            .rules
                            .defaults
                            .get(&col.name.to_ascii_lowercase())
                            .cloned()
                            .unwrap_or(Scalar::Null)
                    })
                    .collect::<Row>();
                let rows = rows
                    .into_iter()
                    .map(|input| {
                        ensure!(
                            input.len() == indexes.len(),
                            "expected {} values for {name}, received {}",
                            indexes.len(),
                            input.len()
                        );
                        let mut row = defaults.clone();
                        for (&i, value) in indexes.iter().zip(input) {
                            if let Some(value) = value {
                                row[i] = value;
                            }
                        }
                        Ok(row)
                    })
                    .collect::<Result<_>>()?;
                self.evaluate(Statement::Insert(name, rows))
            }
            Action::Unique(name, table, columns) => {
                self.build_index(name, table, columns, Some(false))
            }
            Action::Add(table, spec) => self.add_column(&table, spec),
            Action::Drop(table, col) => self.drop_column(&table, &col),
            Action::Rename(table, col, new) => self.rename(&table, col, &new),
        }
    }

    fn install_rules(&mut self, name: &str, spec: Spec) -> Result<()> {
        let table = self.catalog.get_mut(name)?;
        table.rules.defaults.extend(spec.defaults);
        table.rules.checks.extend(spec.checks);
        table.rules.foreign.extend(spec.foreign);
        let mut seq = 0;
        for columns in spec.unique {
            let index = loop {
                seq += 1;
                let id = format!("__unique_{name}_{seq}");
                if !self
                    .catalog
                    .0
                    .values()
                    .flat_map(|t| &t.indexes)
                    .any(|idx| idx.name.eq_ignore_ascii_case(&id))
                {
                    break id;
                }
            };
            self.build_index(index, name.to_owned(), columns, Some(true))?;
        }
        self.catalog.validate_rules()
    }

    fn add_column(&mut self, name: &str, mut spec: Spec) -> Result<QueryResult> {
        let old = self.catalog.get(name)?.clone();
        let column = spec.columns.pop().context("expected new column")?;
        let default = spec
            .defaults
            .get(&column.name.to_ascii_lowercase())
            .cloned()
            .unwrap_or(Scalar::Null);
        let table = self.catalog.get_mut(name)?;
        table.columns.push(column);
        primary_key(&table.columns)?;
        table.rules.checks.append(&mut spec.checks);
        table.check_predicates(&[])?;
        let result = self.rewrite_rows(&old, |row| row.push(default.clone()))?;
        self.install_rules(name, spec)?;
        Ok(result)
    }

    fn drop_column(&mut self, name: &str, col: &str) -> Result<QueryResult> {
        let old = self.catalog.get(name)?.clone();
        let pos = old.index(col)?;
        ensure!(old.key != pos, "cannot drop PRIMARY KEY");
        ensure!(
            !old.indexes.iter().any(|idx| idx.columns.contains(&pos)),
            "column {col} is indexed"
        );
        ensure!(
            !old.rules
                .checks
                .iter()
                .flatten()
                .any(|t| matches!(t,Token::Word(s) if s.eq_ignore_ascii_case(col))),
            "column {col} is used by CHECK"
        );
        let table = self.catalog.get_mut(name)?;
        table.columns.remove(pos);
        table.rules.defaults.remove(&col.to_ascii_lowercase());
        table.key = primary_key(&table.columns)?;
        for index in &mut table.indexes {
            for i in &mut index.columns {
                if *i > pos {
                    *i -= 1;
                }
            }
        }
        self.catalog.validate_rules()?;
        self.rewrite_rows(&old, |row| {
            row.remove(pos);
        })
    }

    fn rewrite_rows(&mut self, old: &Table, transform: impl Fn(&mut Row)) -> Result<QueryResult> {
        let table = self.catalog.get_mut(&old.name)?;
        table.stats = None;
        let mut primary = BPlusTree::create(&mut self.pool, old.order)?;
        visit_rows(old, &mut self.pool, |pool, mut row| {
            transform(&mut row);
            let row = table.check_row(row)?;
            table.check_predicates(&row)?;
            primary.insert(pool, table.row_key(&row)?, record(&row, self.writer)?)
        })?;
        //Every old index encodes only retained values and an unchanged PK.
        table.root = primary.root;
        BPlusTree::open(old.root, old.order).destroy(&mut self.pool)?;
        let mut result = QueryResult::new("ALTER_TABLE", Some(&table.name));
        result.scanned_rows = old.rows;
        Ok(result)
    }

    fn rename(&mut self, name: &str, col: Option<String>, new: &str) -> Result<QueryResult> {
        let current = self.catalog.get(name)?.name.clone();
        let result_name = if let Some(col) = col {
            let table = self.catalog.get_mut(name)?;
            let i = table.index(&col)?;
            table.columns[i].name = new.into();
            primary_key(&table.columns)?;
            if let Some(default) = table.rules.defaults.remove(&col.to_ascii_lowercase()) {
                table
                    .rules
                    .defaults
                    .insert(new.to_ascii_lowercase(), default);
            }
            for t in table.rules.checks.iter_mut().flatten() {
                if let Token::Word(s) = t {
                    replace(s, &col, new);
                }
            }
            for fk in &mut table.rules.foreign {
                for s in &mut fk.columns {
                    replace(s, &col, new);
                }
            }
            for table in self.catalog.0.values_mut() {
                for fk in &mut table.rules.foreign {
                    if fk.parent.eq_ignore_ascii_case(name) {
                        for s in &mut fk.targets {
                            replace(s, &col, new);
                        }
                    }
                }
            }
            current
        } else {
            let mut table = self
                .catalog
                .0
                .remove(&name.to_ascii_lowercase())
                .context("unknown table")?;
            ensure!(
                !self.catalog.0.contains_key(&new.to_ascii_lowercase()),
                "table already exists: {new}"
            );
            table.name = new.into();
            self.catalog.0.insert(new.to_ascii_lowercase(), table);
            for table in self.catalog.0.values_mut() {
                for fk in &mut table.rules.foreign {
                    replace(&mut fk.parent, name, new);
                }
            }
            new.into()
        };
        self.catalog.validate_rules()?;
        Ok(QueryResult::new("ALTER_TABLE", Some(&result_name)))
    }
}

fn replace(s: &mut String, old: &str, new: &str) {
    if s.eq_ignore_ascii_case(old) {
        *s = new.to_owned();
    }
}
