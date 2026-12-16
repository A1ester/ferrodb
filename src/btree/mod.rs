//! Persistent B+ trees for signed primary keys and ordered composite keys.
//!
//! An internal separator is the minimum key of its right subtree. Only
//! leaves own row payloads. The caller persists the root ID after mutation.

mod balance;
pub(crate) mod bulk;
mod cursor;
pub mod key;
mod page;
mod secondary;
mod secondary_page;
mod slotted;
pub(crate) use slotted::Slotted;

pub use cursor::Cursor;
pub(crate) use page::INLINE_LIMIT;
pub use page::MAX_VALUE_SIZE;
pub use secondary::SecondaryTree;

use crate::storage::{BufferPool, PageId};
use anyhow::{bail, ensure, Context, Result};
use balance::Ancestor;
use page::{Entry, Leaf, Node, Payload};
use serde_json::{json, Value};
use std::collections::HashSet;

pub const MIN_ORDER: usize = 4;
pub const MAX_ORDER: usize = 128;
//A non-root branch has at least two children, and page IDs are 32 bits.
const MAX_LEVELS: usize = 32;

#[derive(Clone, Debug)]
pub struct BPlusTree {
    pub root: PageId,
    order: usize,
}

fn check_order(order: usize) -> Result<()> {
    ensure!(
        (MIN_ORDER..=MAX_ORDER).contains(&order),
        "B+ tree order must be between {MIN_ORDER} and {MAX_ORDER}"
    );
    Ok(())
}

impl BPlusTree {
    ///Order is the maximum child count. Each node holds at most order−1 keys.
    pub fn create(pool: &mut BufferPool, order: usize) -> Result<Self> {
        check_order(order)?;
        let root = pool.allocate()?;
        Leaf {
            entries: vec![],
            next: PageId(0),
        }
        .save(pool, root)?;
        Ok(Self { root, order })
    }

    pub fn open(root: PageId, order: usize) -> Self {
        Self { root, order }
    }

    fn descend(&self, pool: &mut BufferPool, key: i64) -> Result<(Vec<Ancestor>, PageId, Leaf)> {
        check_order(self.order)?;
        let mut path = Vec::new();
        let mut id = self.root;
        for _ in 0..MAX_LEVELS {
            match Node::read(pool, id, self.order)? {
                Node::Leaf(leaf) => return Ok((path, id, leaf)),
                Node::Internal(branch) => {
                    let index = branch.keys.partition_point(|&sep| sep <= key);
                    let next = branch.children[index];
                    path.push(Ancestor { id, branch, index });
                    id = next;
                }
            }
        }
        bail!("B+ tree exceeds the page address space or contains a cycle")
    }

    pub fn get(&self, pool: &mut BufferPool, key: i64) -> Result<Option<Vec<u8>>> {
        check_order(self.order)?;
        let mut id = self.root;
        for _ in 0..MAX_LEVELS {
            ensure!(id.0 != 0, "invalid B+ tree page ID");
            let page = pool.read(id)?;
            if &page[..4] == slotted::MAGIC {
                return Slotted::open(&page, self.order)?
                    .lookup(key)?
                    .map(|payload| payload.load(pool))
                    .transpose();
            }
            match Node::decode(&page, self.order)? {
                Node::Leaf(mut leaf) => {
                    return leaf
                        .position(key)
                        .ok()
                        .map(|i| leaf.entries.swap_remove(i).value.load(pool))
                        .transpose();
                }
                Node::Internal(branch) => {
                    id = branch.children[branch.keys.partition_point(|&sep| sep <= key)]
                }
            }
        }
        bail!("B+ tree exceeds the page address space or contains a cycle")
    }

    pub fn insert(&mut self, pool: &mut BufferPool, key: i64, value: Vec<u8>) -> Result<()> {
        let (path, id, mut leaf) = self.descend(pool, key)?;
        let Err(index) = leaf.position(key) else {
            bail!("duplicate primary key {key}");
        };
        let value = Payload::store(pool, value)?;
        leaf.entries.insert(index, Entry { key, value });
        self.save_growing(pool, path, id, Node::Leaf(leaf))
    }

    pub fn update(&mut self, pool: &mut BufferPool, key: i64, value: Vec<u8>) -> Result<()> {
        let (path, id, mut leaf) = self.descend(pool, key)?;
        let index = leaf
            .position(key)
            .map_err(|_| anyhow::anyhow!("missing primary key {key}"))?;
        let new = Entry {
            key,
            value: Payload::store(pool, value)?,
        };
        let old = std::mem::replace(&mut leaf.entries[index], new);
        if old.size() > leaf.entries[index].size() {
            self.save_shrinking(pool, path, id, leaf)?;
        } else {
            self.save_growing(pool, path, id, Node::Leaf(leaf))?;
        }
        old.value.release(pool)
    }

    pub fn delete(&mut self, pool: &mut BufferPool, key: i64) -> Result<bool> {
        let (path, id, mut leaf) = self.descend(pool, key)?;
        let Ok(index) = leaf.position(key) else {
            return Ok(false);
        };
        let old = leaf.entries.remove(index);
        self.save_shrinking(pool, path, id, leaf)?;
        old.value.release(pool)?;
        Ok(true)
    }

    ///Collect a complete inclusive range for callers that need an owned snapshot.
    ///Use `cursor` for incremental reads and early termination.
    pub fn range_scan(
        &self,
        pool: &mut BufferPool,
        low: Option<i64>,
        high: Option<i64>,
    ) -> Result<Vec<(i64, Vec<u8>)>> {
        self.cursor(pool, low, high).collect()
    }

    ///Read the rightmost leaf without changing replacement order or cache statistics.
    pub fn max_key(&self, pool: &mut BufferPool) -> Result<Option<i64>> {
        check_order(self.order)?;
        let mut id = self.root;
        for _ in 0..MAX_LEVELS {
            match Node::decode(&pool.peek(id)?, self.order)? {
                Node::Internal(b) => id = *b.children.last().context("empty internal node")?,
                Node::Leaf(l) => return Ok(l.entries.last().map(|entry| entry.key)),
            }
        }
        bail!("B+ tree exceeds the page address space or contains a cycle")
    }

    ///Visit every tree page once and validate all separator bounds and links.
    pub fn inspect(&self, pool: &mut BufferPool) -> Result<Value> {
        check_order(self.order)?;
        let mut levels = Vec::new();
        let mut current = vec![(self.root, None, None)];
        let mut seen = HashSet::new();
        while !current.is_empty() {
            ensure!(levels.len() < MAX_LEVELS, "B+ tree too deep");
            let mut next = Vec::new();
            let mut level = Vec::with_capacity(current.len());
            let mut leaves = 0;
            for (i, &(id, low, high)) in current.iter().enumerate() {
                ensure!(seen.insert(id), "repeated B+ tree page {}", id.0);
                match Node::decode(&pool.peek(id)?, self.order)? {
                    Node::Leaf(leaf) => {
                        leaves += 1;
                        let keys: Vec<_> = leaf.entries.iter().map(|e| e.key).collect();
                        ensure!(id == self.root || !keys.is_empty(), "empty non-root leaf");
                        ensure!(
                            low.is_none() || low == keys.first().copied(),
                            "invalid leaf minimum"
                        );
                        ensure!(
                            high.is_none() || keys.last().copied() < high,
                            "leaf outside upper bound"
                        );
                        let link = current.get(i + 1).map(|(next, _, _)| next.0);
                        ensure!(link.unwrap_or(0) == leaf.next.0, "invalid leaf link");
                        level.push(
                            json!({"id":id.0,"leaf":true,"keys":keys,"children":[],"next":link}),
                        );
                    }
                    Node::Internal(b) => {
                        ensure!(low < b.keys.first().copied(), "invalid lower separator");
                        ensure!(
                            high.is_none() || b.keys.last().copied() < high,
                            "invalid upper separator"
                        );
                        for (j, &child) in b.children.iter().enumerate() {
                            let lower = if j == 0 { low } else { Some(b.keys[j - 1]) };
                            let upper = b.keys.get(j).copied().or(high);
                            next.push((child, lower, upper));
                        }
                        level.push(json!({"id":id.0,"leaf":false,"keys":b.keys,"children":b.children,"next":null}));
                    }
                }
            }
            ensure!(
                leaves == 0 || leaves == current.len(),
                "mixed B+ tree level"
            );
            levels.push(level);
            current = next;
        }
        Ok(json!({"root":self.root.0,"levels":levels}))
    }

    ///Return all node and overflow pages to the pool. Discard this tree afterward.
    pub fn destroy(&self, pool: &mut BufferPool) -> Result<()> {
        check_order(self.order)?;
        let mut pending = vec![self.root];
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            ensure!(seen.insert(id), "cycle while releasing B+ tree");
            match Node::read(pool, id, self.order)? {
                Node::Leaf(leaf) => {
                    for entry in leaf.entries {
                        entry.value.release(pool)?;
                    }
                }
                Node::Internal(branch) => pending.extend(branch.children),
            }
            pool.free(id)?;
        }
        Ok(())
    }
}
