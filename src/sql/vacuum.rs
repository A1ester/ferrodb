//! VACUUM packs current primary and secondary records into a fresh page
//! layout in one WAL transaction. Older snapshot slots are independent.
use super::{Database, QueryResult};
use crate::btree::{bulk, key, BPlusTree, SecondaryTree};
use crate::storage::{BufferPool, Snapshot, PAGE_SIZE};
use anyhow::{ensure, Context, Result};
use serde_json::json;

impl Database {
    pub(super) fn vacuum(&mut self) -> Result<QueryResult> {
        ensure!(!self.in_transaction(), "VACUUM cannot run in a transaction");
        if let Some(ws) = &self.branch {
            return ws.engine.vacuum();
        }
        let (result, _) = self.rebuild()?;
        Ok(result)
    }

    pub(super) fn rebuild(&mut self) -> Result<(QueryResult, Snapshot)> {
        self.checkpoint()?;
        let before = self.pool.header().pages;
        let old = self.pool.snapshot(None)?;
        let mut source = BufferPool::branch(&old, self.pool.stats().capacity)?;
        self.begin()?;
        self.pool.reset_layout()?;
        let mut result = QueryResult::new("VACUUM", None);
        for table in self.catalog.0.values_mut() {
            let primary = BPlusTree::open(table.root, table.order);
            let mut count = 0;
            let rows = primary.cursor(&mut source, None, None).map(|entry| {
                let (id, data) = entry?;
                table.decode(id, &data)?;
                count += 1;
                Ok((id, data))
            });
            table.root = bulk::primary(&mut self.pool, table.order, rows)?;
            ensure!(count == table.rows, "table count mismatch");
            result.scanned_rows += count;
            for pos in 0..table.indexes.len() {
                let idx = &table.indexes[pos];
                let tree = SecondaryTree::open(idx.root, table.order);
                let keys = tree.cursor(&mut source, &[], None, |pages, id| {
                    let data = primary
                        .get(pages, id)?
                        .context("broken secondary reference")?;
                    let row = table.decode(id, &data)?;
                    let fields = idx
                        .columns
                        .iter()
                        .chain([&table.key])
                        .map(|&i| row[i].clone())
                        .collect::<Vec<_>>();
                    Ok(key::encode(&fields))
                });
                let root = bulk::secondary(&mut self.pool, table.order, count, keys)?;
                table.indexes[pos].root = root;
            }
        }
        self.pool.save_catalog(&self.catalog.bytes()?)?;
        let mut snapshot = self.pool.snapshot(None)?;
        self.commit()?;
        self.checkpoint()?;
        snapshot.refresh(&self.pool);
        let after = self.pool.header().pages;
        result.columns = ["bytes_before", "bytes_after", "pages_reclaimed"]
            .map(String::from)
            .into();
        result.rows.push(vec![
            json!(u64::from(before) * PAGE_SIZE as u64),
            json!(u64::from(after) * PAGE_SIZE as u64),
            json!(before.saturating_sub(after)),
        ]);
        Ok((result, snapshot))
    }
}
