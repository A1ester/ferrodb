//! Sibling operations for insertion, deletion, and size-changing updates.

use super::page::{Branch, Leaf, Node, HEADER};
use super::BPlusTree;
use crate::storage::{BufferPool, PageId, PAGE_SIZE};
use anyhow::{bail, ensure, Context, Result};

const SPACE: usize = PAGE_SIZE - HEADER;

pub(super) struct Ancestor {
    pub id: PageId,
    pub branch: Branch,
    pub index: usize,
}

impl Leaf {
    //Each half must fit both the configured order and the byte budget.
    //Minimize the larger occupancy difference in normalized units.
    pub(super) fn split_point(&self, order: usize) -> Result<usize> {
        let total = self.bytes();
        let n = self.entries.len();
        let mut left = 0;
        let mut best = None;
        for i in 1..n {
            left += self.entries[i - 1].size();
            let right = total - left;
            if i.max(n - i) >= order || left.max(right) > SPACE {
                continue;
            }
            let a = (i * SPACE).max(left * (order - 1));
            let b = ((n - i) * SPACE).max(right * (order - 1));
            let candidate = (a.abs_diff(b), i);
            best = Some(best.map_or(candidate, |old| candidate.min(old)));
        }
        Ok(best.context("no viable leaf split")?.1)
    }
}

impl Node {
    fn fits(&self, order: usize) -> bool {
        match self {
            Self::Leaf(l) => l.entries.len() < order && l.bytes() <= SPACE,
            Self::Internal(b) => b.children.len() <= order,
        }
    }

    fn underfull(&self, order: usize) -> bool {
        match self {
            Self::Leaf(l) => 2 * l.entries.len() < order - 1 && 2 * l.bytes() < SPACE,
            Self::Internal(b) => 2 * b.children.len() < order,
        }
    }

    //Leaf separators are copied, internal separators are promoted.
    fn split(&mut self, right: PageId, order: usize) -> Result<(i64, Node)> {
        match self {
            Self::Leaf(l) => {
                let mid = l.split_point(order)?;
                let entries = l.entries.split_off(mid);
                let next = std::mem::replace(&mut l.next, right);
                Ok((entries[0].key, Self::Leaf(Leaf { entries, next })))
            }
            Self::Internal(b) => {
                let mid = b.children.len() / 2;
                let children = b.children.split_off(mid);
                let keys = b.keys.split_off(mid);
                let separator = b.keys.pop().context("missing split separator")?;
                Ok((separator, Self::Internal(Branch { keys, children })))
            }
        }
    }

    fn append(&mut self, pivot: i64, right_id: PageId, right: Node) -> Result<()> {
        match (self, right) {
            (Self::Leaf(l), Self::Leaf(r)) => {
                ensure!(l.next == right_id, "broken sibling link");
                l.entries.extend(r.entries);
                l.next = r.next;
            }
            (Self::Internal(l), Self::Internal(r)) => {
                l.keys.push(pivot);
                l.keys.extend(r.keys);
                l.children.extend(r.children);
            }
            _ => bail!("incompatible siblings"),
        }
        Ok(())
    }
}

impl BPlusTree {
    pub(super) fn save_growing(
        &mut self,
        pool: &mut BufferPool,
        mut path: Vec<Ancestor>,
        mut id: PageId,
        mut node: Node,
    ) -> Result<()> {
        while !node.fits(self.order) {
            let right_id = pool.allocate()?;
            let (separator, right) = node.split(right_id, self.order)?;
            node.save(pool, id)?;
            right.save(pool, right_id)?;
            if let Some(mut parent) = path.pop() {
                parent.branch.keys.insert(parent.index, separator);
                parent.branch.children.insert(parent.index + 1, right_id);
                id = parent.id;
                node = Node::Internal(parent.branch);
            } else {
                let root = pool.allocate()?;
                Branch {
                    keys: vec![separator],
                    children: vec![id, right_id],
                }
                .save(pool, root)?;
                self.root = root;
                return Ok(());
            }
        }
        node.save(pool, id)
    }

    pub(super) fn save_shrinking(
        &mut self,
        pool: &mut BufferPool,
        path: Vec<Ancestor>,
        mut id: PageId,
        leaf: Leaf,
    ) -> Result<()> {
        let mut minimum = leaf.entries.first().map(|e| e.key);
        let mut node = Node::Leaf(leaf);
        for Ancestor {
            id: parent,
            branch: mut b,
            index,
        } in path.into_iter().rev()
        {
            //The leftmost child inherits the parent's lower bound. Carry
            //its new minimum upward to the first non-leftmost ancestor.
            if index > 0 {
                if let Some(key) = minimum.take() {
                    b.keys[index - 1] = key;
                }
            }
            if node.underfull(self.order) {
                let slot = index.saturating_sub(1);
                let left_id = b.children[slot];
                let right_id = b.children[slot + 1];
                ensure!(left_id != right_id, "aliased siblings");
                let (mut left, right) = if index == 0 {
                    (node, Node::read(pool, right_id, self.order)?)
                } else {
                    (Node::read(pool, left_id, self.order)?, node)
                };
                left.append(b.keys[slot], right_id, right)?;
                if index == 0 {
                    if let Node::Leaf(l) = &left {
                        minimum = l.entries.first().map(|e| e.key);
                    }
                }
                //Merge into the left page, or redistribute over the same
                //pair when their combined contents exceed either limit.
                if left.fits(self.order) {
                    b.keys.remove(slot);
                    b.children.remove(slot + 1);
                    left.save(pool, left_id)?;
                    pool.free(right_id)?;
                } else {
                    let (sep, right) = left.split(right_id, self.order)?;
                    b.keys[slot] = sep;
                    left.save(pool, left_id)?;
                    right.save(pool, right_id)?;
                }
            } else {
                node.save(pool, id)?;
            }
            node = Node::Internal(b);
            id = parent;
        }
        if let Node::Internal(b) = &node {
            if b.children.len() == 1 {
                self.root = b.children[0];
                return pool.free(id);
            }
        }
        node.save(pool, id)
    }
}
