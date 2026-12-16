//! Secondary pages store a bounded prefix plus an optional immutable suffix.
//! A separator borrows the leaf's suffix chain. The leaf owns reclamation.

use crate::storage::{BufferPool, Page, PageId, PAGE_SIZE};
use anyhow::{ensure, Context, Result};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::Write;

const HEADER: usize = 12;
const SPACE: usize = PAGE_SIZE - HEADER;
const LEAF: &[u8; 4] = b"BSL1";
const INTERNAL: &[u8; 4] = b"BSI1";
const OVERFLOW: &[u8; 4] = b"BSO1";

fn prefix_size(order: usize) -> usize {
    //Length, optional suffix pointer, and right child need at most 12 bytes.
    (SPACE / (order - 1) - 12).min(1000)
}

fn page(kind: &[u8; 4], count: usize, prefix: usize, link: PageId) -> Page {
    let mut data = [0; PAGE_SIZE];
    data[..4].copy_from_slice(kind);
    data[4..6].copy_from_slice(&(count as u16).to_le_bytes());
    data[6..8].copy_from_slice(&(prefix as u16).to_le_bytes());
    data[8..12].copy_from_slice(&link.0.to_le_bytes());
    data
}

fn fetch(pool: &mut BufferPool, id: PageId, peek: bool) -> Result<Page> {
    if peek {
        pool.peek(id)
    } else {
        pool.read(id)
    }
}

fn read_u32(input: &mut &[u8]) -> Result<u32> {
    let bytes = input.get(..4).context("truncated secondary page")?;
    *input = &input[4..];
    Ok(u32::from_le_bytes(bytes.try_into()?))
}

fn pointer(input: &mut &[u8]) -> Result<PageId> {
    let id = read_u32(input)?;
    ensure!(id > 0, "zero secondary page pointer");
    Ok(PageId(id))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key {
    prefix: Vec<u8>,
    len: usize,
    tail: PageId,
}

impl Key {
    pub fn new(pool: &mut BufferPool, mut bytes: Vec<u8>, order: usize) -> Result<Self> {
        let len = bytes.len();
        ensure!(
            u32::try_from(len).is_ok(),
            "secondary key exceeds u32 byte length"
        );
        let inline = len.min(prefix_size(order));
        let mut tail = PageId(0);
        for chunk in bytes[inline..].chunks(SPACE).rev() {
            let mut data = page(OVERFLOW, chunk.len(), 0, tail);
            data[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
            tail = pool.allocate()?;
            pool.write(tail, data)?;
        }
        bytes.truncate(inline);
        bytes.shrink_to_fit();
        Ok(Self {
            prefix: bytes,
            len,
            tail,
        })
    }

    fn walk(
        &self,
        pool: &mut BufferPool,
        peek: bool,
        mut visit: impl FnMut(&mut BufferPool, PageId, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut id = self.tail;
        let mut left = self.len - self.prefix.len();
        ensure!(
            left.div_ceil(SPACE) < pool.header().pages as usize,
            "secondary chain longer than database"
        );
        let mut seen = HashSet::new();
        while left > 0 {
            ensure!(id.0 != 0, "truncated secondary key chain");
            if self.len - self.prefix.len() > SPACE {
                ensure!(seen.insert(id), "cycle in secondary overflow chain");
            }
            let data = fetch(pool, id, peek)?;
            let len = left.min(SPACE);
            ensure!(
                &data[..4] == OVERFLOW
                    && u32::from_le_bytes(data[4..8].try_into()?) as usize == len,
                "invalid secondary overflow page"
            );
            visit(pool, id, &data[HEADER..HEADER + len])?;
            id = PageId(u32::from_le_bytes(data[8..12].try_into()?));
            left -= len;
        }
        ensure!(id.0 == 0, "excess secondary overflow pages");
        Ok(())
    }

    pub fn release(&self, pool: &mut BufferPool) -> Result<()> {
        self.walk(pool, false, |pool, id, _| pool.free(id))
    }

    pub fn bytes(&self, pool: &mut BufferPool, peek: bool) -> Result<Cow<'_, [u8]>> {
        if self.tail.0 == 0 {
            return Ok(Cow::Borrowed(&self.prefix));
        }
        let mut result = self.prefix.clone();
        self.walk(pool, peek, |_, _, chunk| {
            result.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(Cow::Owned(result))
    }

    pub fn compare(&self, pool: &mut BufferPool, target: &[u8]) -> Result<Ordering> {
        let shared = self.prefix.len().min(target.len());
        let cmp = self.prefix[..shared].cmp(&target[..shared]);
        if cmp != Ordering::Equal {
            return Ok(cmp);
        }
        if self.tail.0 == 0 || target.len() <= self.prefix.len() {
            return Ok(self.len.cmp(&target.len()));
        }
        Ok(self.bytes(pool, false)?.as_ref().cmp(target))
    }
}

pub(super) struct Node {
    pub keys: Vec<Key>,
    pub children: Vec<PageId>,
    pub next: PageId,
}

impl Node {
    pub fn leaf(&self) -> bool {
        self.children.is_empty()
    }

    pub fn read(pool: &mut BufferPool, id: PageId, order: usize, peek: bool) -> Result<Self> {
        let data = fetch(pool, id, peek)?;
        let leaf = &data[..4] == LEAF;
        ensure!(
            leaf || &data[..4] == INTERNAL,
            "unexpected secondary page kind"
        );
        let count = u16::from_le_bytes(data[4..6].try_into()?) as usize;
        let prefix = u16::from_le_bytes(data[6..8].try_into()?) as usize;
        ensure!(
            count < order && (leaf || count > 0) && prefix == prefix_size(order),
            "invalid secondary node header"
        );
        let mut input = &data[8..];
        let mut keys: Vec<Key> = Vec::with_capacity(count);
        let mut children = Vec::new();
        let next = if leaf {
            PageId(read_u32(&mut input)?)
        } else {
            children.reserve(count + 1);
            children.push(pointer(&mut input)?);
            PageId(0)
        };
        for _ in 0..count {
            let len = read_u32(&mut input)? as usize;
            ensure!(len >= 9, "truncated secondary key");
            let inline = len.min(prefix);
            let bytes = input
                .get(..inline)
                .context("truncated secondary key prefix")?;
            input = &input[inline..];
            let tail = if len > inline {
                pointer(&mut input)?
            } else {
                PageId(0)
            };
            if let Some(prev) = keys.last() {
                ensure!(prev.prefix.as_slice() <= bytes, "unordered secondary keys");
            }
            keys.push(Key {
                prefix: bytes.to_vec(),
                len,
                tail,
            });
            if !leaf {
                children.push(pointer(&mut input)?);
            }
        }
        Ok(Self {
            keys,
            children,
            next,
        })
    }

    pub fn save(&self, pool: &mut BufferPool, id: PageId, order: usize) -> Result<()> {
        ensure!(
            self.keys.len() < order && (self.leaf() || self.children.len() == self.keys.len() + 1),
            "invalid secondary node size"
        );
        let (kind, link) = if self.leaf() {
            (LEAF, self.next)
        } else {
            (INTERNAL, self.children[0])
        };
        let mut data = page(kind, self.keys.len(), prefix_size(order), link);
        let mut output = &mut data[HEADER..];
        for (i, key) in self.keys.iter().enumerate() {
            output.write_all(&(key.len as u32).to_le_bytes())?;
            output.write_all(&key.prefix)?;
            if key.tail.0 != 0 {
                output.write_all(&key.tail.0.to_le_bytes())?;
            }
            if !self.leaf() {
                output.write_all(&self.children[i + 1].0.to_le_bytes())?;
            }
        }
        pool.write(id, data)
    }

    ///Lower bound at leaves, upper bound at internal separators.
    pub fn position(&self, pool: &mut BufferPool, target: &[u8]) -> Result<usize> {
        let (mut lo, mut hi) = (0, self.keys.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let cmp = self.keys[mid].compare(pool, target)?;
            if cmp.is_lt() || (!self.leaf() && cmp.is_eq()) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}
