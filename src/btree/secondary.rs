//! One persistent B+ tree per secondary index. The composite key includes
//! the primary key, so duplicate indexed values occupy separate leaf slots.

use super::secondary_page::{Key, Node};
use super::{check_order, key, MAX_LEVELS};
use crate::storage::{BufferPool, PageId};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Clone, Debug)]
pub struct SecondaryTree {
    pub root: PageId,
    order: usize,
}

struct Ancestor {
    id: PageId,
    branch: Node,
    slot: usize,
}

impl Node {
    fn split(&mut self, right_id: PageId) -> Result<(Key, Node)> {
        if self.leaf() {
            let keys = self.keys.split_off(self.keys.len() / 2);
            let next = std::mem::replace(&mut self.next, right_id);
            Ok((
                keys[0].clone(),
                Node {
                    keys,
                    children: vec![],
                    next,
                },
            ))
        } else {
            let mid = self.children.len() / 2;
            let children = self.children.split_off(mid);
            let keys = self.keys.split_off(mid);
            let pivot = self.keys.pop().context("missing secondary separator")?;
            Ok((
                pivot,
                Node {
                    keys,
                    children,
                    next: PageId(0),
                },
            ))
        }
    }

    fn underfull(&self, order: usize) -> bool {
        if self.leaf() {
            2 * self.keys.len() < order - 1
        } else {
            2 * self.children.len() < order
        }
    }

    fn matches(&self, pool: &mut BufferPool, pos: usize, key: &[u8]) -> Result<bool> {
        match self.keys.get(pos) {
            Some(stored) => Ok(stored.compare(pool, key)?.is_eq()),
            None => Ok(false),
        }
    }
}

impl SecondaryTree {
    pub fn create(pool: &mut BufferPool, order: usize) -> Result<Self> {
        check_order(order)?;
        let root = pool.allocate()?;
        Node {
            keys: vec![],
            children: vec![],
            next: PageId(0),
        }
        .save(pool, root, order)?;
        Ok(Self::open(root, order))
    }

    pub fn open(root: PageId, order: usize) -> Self {
        Self { root, order }
    }

    fn descend(
        &self,
        pool: &mut BufferPool,
        key: &[u8],
        mut path: Option<&mut Vec<Ancestor>>,
    ) -> Result<(PageId, Node, usize)> {
        check_order(self.order)?;
        let mut id = self.root;
        for _ in 0..MAX_LEVELS {
            let branch = Node::read(pool, id, self.order, false)?;
            let slot = branch.position(pool, key)?;
            if branch.leaf() {
                return Ok((id, branch, slot));
            }
            let child = branch.children[slot];
            if let Some(path) = path.as_mut() {
                path.push(Ancestor { id, branch, slot });
            }
            id = child;
        }
        bail!("secondary tree too deep")
    }

    pub fn insert(&mut self, pool: &mut BufferPool, key: Vec<u8>) -> Result<()> {
        key::primary_key(&key)?;
        let mut path = vec![];
        let (mut id, mut node, pos) = self.descend(pool, &key, Some(&mut path))?;
        ensure!(!node.matches(pool, pos, &key)?, "duplicate secondary key");
        node.keys.insert(pos, Key::new(pool, key, self.order)?);
        while node.keys.len() >= self.order {
            let right_id = pool.allocate()?;
            let (pivot, right) = node.split(right_id)?;
            node.save(pool, id, self.order)?;
            right.save(pool, right_id, self.order)?;
            if let Some(mut parent) = path.pop() {
                parent.branch.keys.insert(parent.slot, pivot);
                parent.branch.children.insert(parent.slot + 1, right_id);
                node = parent.branch;
                id = parent.id;
            } else {
                node = Node {
                    keys: vec![pivot],
                    children: vec![id, right_id],
                    next: PageId(0),
                };
                id = pool.allocate()?;
                self.root = id;
            }
        }
        node.save(pool, id, self.order)
    }

    ///Restore the minimum occupancy of one child, retaining the left page.
    fn rebalance(
        &self,
        pool: &mut BufferPool,
        parent: &mut Node,
        index: usize,
        node: Node,
    ) -> Result<()> {
        let slot = index.saturating_sub(1);
        let left_id = parent.children[slot];
        let right_id = parent.children[slot + 1];
        ensure!(left_id != right_id, "aliased secondary siblings");
        let (mut left, right) = if index == 0 {
            (node, Node::read(pool, right_id, self.order, false)?)
        } else {
            (Node::read(pool, left_id, self.order, false)?, node)
        };
        ensure!(left.leaf() == right.leaf(), "mixed secondary siblings");
        if left.leaf() {
            ensure!(left.next == right_id, "invalid secondary sibling link");
            left.next = right.next;
        } else {
            left.keys.push(parent.keys[slot].clone());
            left.children.extend(right.children);
        }
        left.keys.extend(right.keys);
        if left.keys.len() < self.order {
            parent.keys.remove(slot);
            parent.children.remove(slot + 1);
            pool.free(right_id)?;
        } else {
            let (new_pivot, right) = left.split(right_id)?;
            parent.keys[slot] = new_pivot;
            right.save(pool, right_id, self.order)?;
        }
        left.save(pool, left_id, self.order)
    }

    pub fn delete(&mut self, pool: &mut BufferPool, key: &[u8]) -> Result<()> {
        let mut path = vec![];
        let (mut id, mut node, pos) = self.descend(pool, key, Some(&mut path))?;
        ensure!(node.matches(pool, pos, key)?, "missing secondary key");
        let removed = node.keys.remove(pos);
        //Every non-root leaf had at least two entries before this deletion.
        let mut minimum = if pos == 0 {
            node.keys.first().cloned()
        } else {
            None
        };
        for Ancestor {
            id: parent_id,
            mut branch,
            slot,
        } in path.into_iter().rev()
        {
            let underfull = node.underfull(self.order);
            if !underfull && minimum.is_none() {
                node.save(pool, id, self.order)?;
                return removed.release(pool);
            }
            //Pass a new leftmost minimum up to the first ancestor that stores it.
            if slot > 0 {
                if let Some(pivot) = minimum.take() {
                    branch.keys[slot - 1] = pivot;
                }
            }
            if underfull {
                self.rebalance(pool, &mut branch, slot, node)?;
            } else {
                node.save(pool, id, self.order)?;
            }
            id = parent_id;
            node = branch;
        }
        if node.children.len() == 1 {
            self.root = node.children[0];
            pool.free(id)?;
        } else {
            node.save(pool, id, self.order)?;
        }
        removed.release(pool)
    }

    ///Lazily read [lo, hi) and perform one lookup per matching primary ID.
    ///No data page is read until the caller requests the first item.
    pub fn cursor<'a, T>(
        &self,
        pool: &'a mut BufferPool,
        lo: &[u8],
        hi: Option<&[u8]>,
        mut lookup: impl FnMut(&mut BufferPool, i64) -> Result<T> + 'a,
    ) -> impl Iterator<Item = Result<T>> + 'a {
        let mut cursor = RangeCursor::new(self, lo, hi);
        let mut done = false;
        std::iter::from_fn(move || {
            if done {
                return None;
            }
            let result = cursor
                .next_id(pool)
                .and_then(|id| id.map(|id| lookup(pool, id)).transpose());
            done = !matches!(result, Ok(Some(_)));
            result.transpose()
        })
    }

    ///Visit primary IDs in [lo, hi). Returning false ends the scan immediately.
    pub fn visit(
        &self,
        pool: &mut BufferPool,
        lo: &[u8],
        hi: Option<&[u8]>,
        mut f: impl FnMut(&mut BufferPool, i64) -> Result<bool>,
    ) -> Result<()> {
        let mut cursor = RangeCursor::new(self, lo, hi);
        while let Some(id) = cursor.next_id(pool)? {
            if !f(pool, id)? {
                break;
            }
        }
        Ok(())
    }

    pub fn scan(
        &self,
        pool: &mut BufferPool,
        lo: &[u8],
        hi: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let mut ids = vec![];
        if limit > 0 {
            self.visit(pool, lo, hi, |_, id| {
                ids.push(id);
                Ok(ids.len() < limit)
            })?;
        }
        Ok(ids)
    }

    ///Validate separator ownership, ordering and sibling links via bypass reads.
    pub fn inspect(&self, pool: &mut BufferPool) -> Result<Value> {
        check_order(self.order)?;
        let mut levels = vec![];
        let mut current = vec![(self.root, None::<Key>)];
        let mut seen = HashSet::new();
        while !current.is_empty() {
            ensure!(levels.len() < MAX_LEVELS, "secondary tree too deep");
            let mut next = vec![];
            let mut level = vec![];
            let mut leaves = 0;
            let mut previous = None::<Vec<u8>>;
            for (i, (id, low)) in current.iter().enumerate() {
                ensure!(seen.insert(*id), "repeated secondary page");
                let node = Node::read(pool, *id, self.order, true)?;
                ensure!(
                    *id == self.root || !node.underfull(self.order),
                    "underfull secondary node"
                );
                let mut keys = Vec::with_capacity(node.keys.len());
                for stored in &node.keys {
                    let bytes = stored.bytes(pool, true)?;
                    ensure!(
                        previous.as_deref().is_none_or(|p| p < bytes.as_ref()),
                        "unordered secondary level"
                    );
                    key::primary_key(&bytes)?;
                    keys.push(key::display(&bytes)?);
                    previous = Some(bytes.into_owned());
                }
                if node.leaf() {
                    leaves += 1;
                    ensure!(
                        low.is_none() || low.as_ref() == node.keys.first(),
                        "invalid secondary minimum"
                    );
                    let link = current.get(i + 1).map(|(id, _)| id.0);
                    ensure!(
                        link.unwrap_or(0) == node.next.0,
                        "invalid secondary leaf link"
                    );
                    level
                        .push(json!({"id":id.0,"leaf":true,"keys":keys,"children":[],"next":link}));
                } else {
                    next.push((node.children[0], low.clone()));
                    next.extend(
                        node.children
                            .iter()
                            .skip(1)
                            .copied()
                            .zip(node.keys.into_iter().map(Some)),
                    );
                    level.push(json!({"id":id.0,"leaf":false,"keys":keys,"children":node.children,"next":null}));
                }
            }
            ensure!(
                leaves == 0 || leaves == current.len(),
                "mixed secondary level"
            );
            levels.push(level);
            current = next;
        }
        Ok(json!({"root":self.root.0, "levels":levels}))
    }

    pub fn destroy(&self, pool: &mut BufferPool) -> Result<()> {
        check_order(self.order)?;
        let mut pending = vec![self.root];
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            ensure!(seen.insert(id), "cycle while releasing secondary tree");
            let node = Node::read(pool, id, self.order, false)?;
            if node.leaf() {
                for key in node.keys {
                    key.release(pool)?;
                }
            } else {
                pending.extend(node.children);
            }
            pool.free(id)?;
        }
        Ok(())
    }
}

struct RangeCursor {
    tree: SecondaryTree,
    lo: Vec<u8>,
    hi: Option<Vec<u8>>,
    current: Option<(Node, usize)>,
    previous: Vec<u8>,
}

impl RangeCursor {
    fn new(tree: &SecondaryTree, lo: &[u8], hi: Option<&[u8]>) -> Self {
        Self {
            tree: tree.clone(),
            lo: lo.to_vec(),
            hi: hi.map(<[u8]>::to_vec),
            current: None,
            previous: vec![],
        }
    }

    fn next_id(&mut self, pool: &mut BufferPool) -> Result<Option<i64>> {
        if self.current.is_none() {
            if self.hi.as_ref().is_some_and(|end| end <= &self.lo) {
                return Ok(None);
            }
            let (_, leaf, pos) = self.tree.descend(pool, &self.lo, None)?;
            self.current = Some((leaf, pos));
        }
        let (leaf, pos) = self.current.as_mut().context("missing secondary leaf")?;
        if *pos == leaf.keys.len() {
            if leaf.next.0 == 0 {
                return Ok(None);
            }
            *leaf = Node::read(pool, leaf.next, self.tree.order, false)?;
            ensure!(
                leaf.leaf() && !leaf.keys.is_empty(),
                "invalid secondary leaf link"
            );
            *pos = 0;
        }
        let bytes = leaf.keys[*pos].bytes(pool, false)?;
        let key = bytes.as_ref();
        if self.hi.as_deref().is_some_and(|end| key >= end) {
            return Ok(None);
        }
        ensure!(
            key >= self.lo.as_slice() && self.previous.as_slice() < key,
            "unordered secondary leaf chain"
        );
        self.previous.clear();
        self.previous.extend_from_slice(key);
        *pos += 1;
        Ok(Some(key::primary_key(key)?))
    }
}
