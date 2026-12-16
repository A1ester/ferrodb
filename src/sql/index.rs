//! Catalog and data-page changes share the statement's WAL transaction.
use super::catalog::{Index, Row, Table};
use super::{Database, QueryResult};
use crate::btree::{key, BPlusTree, SecondaryTree};
use crate::storage::BufferPool;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

impl Index {
    fn insert(
        &self,
        tree: &mut SecondaryTree,
        pool: &mut BufferPool,
        row: &Row,
        pk: usize,
        unique: bool,
    ) -> Result<()> {
        //NULLs are distinct for uniqueness, including partial-NULL tuples.
        let fields = self
            .columns
            .iter()
            .map(|&i| row[i].clone())
            .collect::<Vec<_>>();
        let mut bytes = key::encode(&fields);
        if unique && !fields.contains(&super::Scalar::Null) {
            let high = key::successor(&bytes);
            ensure!(
                tree.scan(pool, &bytes, high.as_deref(), 1)?.is_empty(),
                "UNIQUE constraint failed: {}",
                self.name
            );
        }
        bytes.extend(key::encode(std::slice::from_ref(&row[pk])));
        tree.insert(pool, bytes)
    }
    fn tuple(&self, row: &Row, pk: usize) -> Vec<u8> {
        let fields: Vec<_> = self
            .columns
            .iter()
            .chain([&pk])
            .map(|&i| row[i].clone())
            .collect();
        key::encode(&fields)
    }
}

impl Table {
    pub(super) fn maintain(
        &mut self,
        pool: &mut BufferPool,
        old: Option<&Row>,
        new: Option<&Row>,
    ) -> Result<()> {
        //All row mutations pass here, including certified MVCC merges.
        self.stats = None;
        if let Some(row) = new {
            self.check_predicates(row)?;
        }
        for index in &mut self.indexes {
            if let (Some(a), Some(b)) = (old, new) {
                if a[self.key] == b[self.key] && index.columns.iter().all(|&i| a[i] == b[i]) {
                    continue;
                }
            }
            let mut tree = SecondaryTree::open(index.root, self.order);
            if let Some(row) = old {
                tree.delete(pool, &index.tuple(row, self.key))?;
            }
            if let Some(row) = new {
                index.insert(
                    &mut tree,
                    pool,
                    row,
                    self.key,
                    self.rules
                        .unique
                        .contains_key(&index.name.to_ascii_lowercase()),
                )?;
            }
            index.root = tree.root;
        }
        Ok(())
    }
}

impl Database {
    pub fn inspect_index(&mut self, table: &str, index: &str) -> Result<Value> {
        let table = self.catalog.get(table)?;
        let idx = table
            .indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(index))
            .with_context(|| format!("unknown index: {index}"))?;
        SecondaryTree::open(idx.root, table.order).inspect(&mut self.pool)
    }

    pub(super) fn create_index(
        &mut self,
        name: String,
        table: String,
        names: Vec<String>,
    ) -> Result<QueryResult> {
        self.build_index(name, table, names, None)
    }
    pub(super) fn build_index(
        &mut self,
        name: String,
        table: String,
        names: Vec<String>,
        unique: Option<bool>,
    ) -> Result<QueryResult> {
        ensure!(!name.eq_ignore_ascii_case("primary"), "PRIMARY is reserved");
        ensure!(
            !self
                .catalog
                .0
                .values()
                .flat_map(|t| &t.indexes)
                .any(|i| i.name.eq_ignore_ascii_case(&name)),
            "index already exists: {name}"
        );
        let table = self.catalog.get_mut(&table)?;
        let columns = names
            .iter()
            .map(|c| table.index(c))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !columns.is_empty() && columns.iter().collect::<HashSet<_>>().len() == columns.len(),
            "expected distinct index columns"
        );
        let mut tree = SecondaryTree::create(&mut self.pool, table.order)?;
        let mut index = Index {
            name,
            columns,
            root: tree.root,
        };
        let primary = BPlusTree::open(table.root, table.order);
        //Release the cursor borrow between batches. Cap buffered key bytes too:
        //one overflow record can be far larger than a whole leaf.
        let mut next = Some(i64::MIN);
        let mut result = QueryResult::new("CREATE_INDEX", Some(&table.name));
        while let Some(start) = next.take() {
            let mut batch = Vec::new();
            let mut buffered = 0;
            for item in primary.cursor(&mut self.pool, Some(start), None).take(256) {
                let (pk, data) = item?;
                buffered += data.len();
                batch.push(table.decode(pk, &data)?);
                next = pk.checked_add(1);
                if buffered >= 1 << 20 {
                    break;
                }
            }
            result.scanned_rows += batch.len();
            for entry in batch {
                index.insert(
                    &mut tree,
                    &mut self.pool,
                    &entry,
                    table.key,
                    unique.is_some(),
                )?;
            }
        }
        ensure!(
            result.scanned_rows == table.rows,
            "catalog cardinality mismatch"
        );
        index.root = tree.root;
        if let Some(protected) = unique {
            table
                .rules
                .unique
                .insert(index.name.to_ascii_lowercase(), protected);
        }
        table.indexes.push(index);
        Ok(result)
    }

    pub(super) fn drop_index(&mut self, name: &str) -> Result<QueryResult> {
        for table in self.catalog.0.values_mut() {
            if let Some(pos) = table
                .indexes
                .iter()
                .position(|i| i.name.eq_ignore_ascii_case(name))
            {
                let folded = name.to_ascii_lowercase();
                ensure!(
                    table.rules.unique.get(&folded) != Some(&true),
                    "index {name} enforces a UNIQUE constraint"
                );
                table.rules.unique.remove(&folded);
                let index = table.indexes.remove(pos);
                SecondaryTree::open(index.root, table.order).destroy(&mut self.pool)?;
                return Ok(QueryResult::new("DROP_INDEX", Some(&table.name)));
            }
        }
        bail!("unknown index: {name}")
    }
}
