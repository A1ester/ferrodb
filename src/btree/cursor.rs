//! A cursor pins the mutable pool borrow, so its leaf links cannot be
//! invalidated by a concurrent insert or deletion on the same database.
use super::{BPlusTree, Entry, Node};
use crate::storage::{BufferPool, PageId};
use anyhow::{bail, ensure, Context, Result};
use std::iter::Once;
use std::vec::IntoIter;

///Lazy traversal of inclusive, ordered key ranges. It retains one decoded
///leaf and fetches overflow data only for entries pulled by the consumer.
pub struct Cursor<'a, R = Once<(i64, i64)>> {
    tree: &'a BPlusTree,
    pool: &'a mut BufferPool,
    ranges: R,
    entries: IntoIter<Entry>,
    next_leaf: PageId,
    last: Option<i64>,
    upper: i64,
    done: bool,
}

impl BPlusTree {
    pub fn cursor<'a>(
        &'a self,
        pool: &'a mut BufferPool,
        low: Option<i64>,
        high: Option<i64>,
    ) -> Cursor<'a> {
        self.ranges(
            pool,
            std::iter::once((low.unwrap_or(i64::MIN), high.unwrap_or(i64::MAX))),
        )
    }

    pub(crate) fn ranges<'a, R: Iterator<Item = (i64, i64)>>(
        &'a self,
        pool: &'a mut BufferPool,
        ranges: R,
    ) -> Cursor<'a, R> {
        Cursor {
            tree: self,
            pool,
            ranges,
            entries: Vec::new().into_iter(),
            next_leaf: PageId(0),
            last: None,
            upper: 0,
            done: false,
        }
    }
}

impl<R: Iterator<Item = (i64, i64)>> Cursor<'_, R> {
    fn pull(&mut self) -> Result<Option<(i64, Vec<u8>)>> {
        loop {
            if let Some(entry) = self.entries.next() {
                if entry.key <= self.upper {
                    return Ok(Some((entry.key, entry.value.load(self.pool)?)));
                }
                self.entries = Vec::new().into_iter();
                self.next_leaf = PageId(0);
            }
            if self.next_leaf.0 != 0 && self.last != Some(self.upper) {
                let Node::Leaf(leaf) = Node::read(self.pool, self.next_leaf, self.tree.order)?
                else {
                    bail!("leaf points to an internal page");
                };
                let first = leaf.entries.first().context("empty leaf in chain")?.key;
                ensure!(
                    first > self.last.context("empty predecessor")?,
                    "out-of-order leaf chain"
                );
                self.last = leaf.entries.last().map(|e| e.key);
                self.next_leaf = leaf.next;
                self.entries = leaf.entries.into_iter();
                continue;
            }
            let Some((low, high)) = self.ranges.next() else {
                return Ok(None);
            };
            self.next_leaf = PageId(0);
            if low > high {
                continue;
            }
            if low == high {
                if let Some(value) = self.tree.get(self.pool, low)? {
                    return Ok(Some((low, value)));
                }
                continue;
            }
            let (_, _, leaf) = self.tree.descend(self.pool, low)?;
            self.upper = high;
            self.next_leaf = leaf.next;
            self.last = leaf.entries.last().map(|e| e.key);
            let start = leaf.entries.partition_point(|e| e.key < low);
            self.entries = leaf.entries.into_iter();
            //Discard the prefix without loading out-of-range overflow chains.
            if start > 0 {
                self.entries.nth(start - 1);
            }
        }
    }
}

impl<R: Iterator<Item = (i64, i64)>> Iterator for Cursor<'_, R> {
    type Item = Result<(i64, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = self.pull();
        self.done = !matches!(result, Ok(Some(_)));
        result.transpose()
    }
}
