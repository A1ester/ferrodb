//! Little-endian page codecs. A row's declared length determines whether
//! its bytes live on the leaf or in a private chain of overflow pages.

use crate::storage::{BufferPool, Page, PageId, PAGE_SIZE};
use anyhow::{bail, ensure, Context, Result};
use std::io::{Read, Write};

pub const MAX_VALUE_SIZE: usize = 16 * 1024 * 1024;
pub(super) const HEADER: usize = 12;
pub(crate) const INLINE_LIMIT: usize = 1000;
const CHUNK: usize = PAGE_SIZE - HEADER;
const LEAF: &[u8; 4] = b"BPL1";
const INTERNAL: &[u8; 4] = b"BPI1";
const OVERFLOW: &[u8; 4] = b"BPO1";

fn header(tag: &[u8; 4], count: usize, link: PageId) -> Result<Page> {
    let mut page = [0; PAGE_SIZE];
    page[..4].copy_from_slice(tag);
    page[4..6].copy_from_slice(&u16::try_from(count)?.to_le_bytes());
    page[8..12].copy_from_slice(&link.0.to_le_bytes());
    Ok(page)
}

fn fields(page: &Page) -> Result<(usize, PageId)> {
    ensure!(page[6..8] == [0, 0], "unknown B+ tree page flags");
    let count = u16::from_le_bytes(page[4..6].try_into()?);
    let link = PageId(u32::from_le_bytes(page[8..12].try_into()?));
    Ok((usize::from(count), link))
}

fn read_key(input: &mut &[u8]) -> Result<i64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    Ok(i64::from_le_bytes(bytes))
}

fn read_u32(input: &mut &[u8]) -> Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_child(input: &mut &[u8]) -> Result<PageId> {
    let id = PageId(read_u32(input)?);
    ensure!(id.0 != 0, "null child on a B+ tree page");
    Ok(id)
}

#[derive(Debug)]
pub(super) enum Payload {
    Local(Vec<u8>),
    External { length: usize, first: PageId },
}

impl Payload {
    pub fn store(pool: &mut BufferPool, bytes: Vec<u8>) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_VALUE_SIZE,
            "row exceeds the 16 MiB limit"
        );
        if bytes.len() <= INLINE_LIMIT {
            return Ok(Self::Local(bytes));
        }
        //Building from the tail avoids updating pages after allocating them.
        let mut first = PageId(0);
        for chunk in bytes.chunks(CHUNK).rev() {
            let mut page = header(OVERFLOW, chunk.len(), first)?;
            page[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
            first = pool.allocate()?;
            pool.write(first, page)?;
        }
        Ok(Self::External {
            length: bytes.len(),
            first,
        })
    }

    fn decode(input: &mut &[u8]) -> Result<Self> {
        let length = read_u32(input)? as usize;
        ensure!(length <= MAX_VALUE_SIZE, "invalid row length");
        if length > INLINE_LIMIT {
            Ok(Self::External {
                length,
                first: read_child(input)?,
            })
        } else {
            let mut bytes = vec![0; length];
            input.read_exact(&mut bytes)?;
            Ok(Self::Local(bytes))
        }
    }

    fn encode(&self, out: &mut &mut [u8]) -> Result<()> {
        match self {
            Self::Local(bytes) => {
                out.write_all(&u32::try_from(bytes.len())?.to_le_bytes())?;
                out.write_all(bytes)?;
            }
            Self::External { length, first } => {
                out.write_all(&u32::try_from(*length)?.to_le_bytes())?;
                out.write_all(&first.0.to_le_bytes())?;
            }
        }
        Ok(())
    }

    pub fn load(self, pool: &mut BufferPool) -> Result<Vec<u8>> {
        match self {
            Self::Local(bytes) => Ok(bytes),
            Self::External { length, first } => {
                let mut result = Vec::with_capacity(length);
                walk_chain(pool, first, length, |_, _, bytes| {
                    result.extend_from_slice(bytes);
                    Ok(())
                })?;
                Ok(result)
            }
        }
    }

    pub fn release(self, pool: &mut BufferPool) -> Result<()> {
        if let Self::External { length, first } = self {
            walk_chain(pool, first, length, |pool, id, _| pool.free(id))?;
        }
        Ok(())
    }
}

//Every non-final overflow page is full. The row length bounds the number
//of steps even if a damaged next pointer introduces a cycle.
fn walk_chain(
    pool: &mut BufferPool,
    mut id: PageId,
    mut remaining: usize,
    mut visit: impl FnMut(&mut BufferPool, PageId, &[u8]) -> Result<()>,
) -> Result<()> {
    while remaining != 0 {
        let page = pool.read(id)?;
        ensure!(&page[..4] == OVERFLOW, "invalid overflow page {}", id.0);
        let (size, next) = fields(&page)?;
        ensure!(size == remaining.min(CHUNK), "invalid overflow length");
        remaining -= size;
        ensure!((next.0 == 0) == (remaining == 0), "invalid overflow link");
        visit(pool, id, &page[HEADER..HEADER + size])?;
        id = next;
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct Entry {
    pub key: i64,
    pub value: Payload,
}

impl Entry {
    pub fn size(&self) -> usize {
        12 + match &self.value {
            Payload::Local(bytes) => bytes.len(),
            Payload::External { .. } => 4,
        }
    }
}

#[derive(Debug)]
pub(super) struct Leaf {
    pub entries: Vec<Entry>,
    pub next: PageId,
}

impl Leaf {
    pub fn bytes(&self) -> usize {
        self.entries.iter().map(Entry::size).sum()
    }

    pub fn position(&self, key: i64) -> Result<usize, usize> {
        self.entries.binary_search_by_key(&key, |entry| entry.key)
    }

    pub fn save(&self, pool: &mut BufferPool, id: PageId) -> Result<()> {
        let mut page = header(LEAF, self.entries.len(), self.next)?;
        let mut out = &mut page[HEADER..];
        for entry in &self.entries {
            out.write_all(&entry.key.to_le_bytes())?;
            entry.value.encode(&mut out)?;
        }
        pool.write(id, page)
    }
}

#[derive(Debug)]
pub(super) struct Branch {
    pub keys: Vec<i64>,
    pub children: Vec<PageId>,
}

impl Branch {
    pub fn save(&self, pool: &mut BufferPool, id: PageId) -> Result<()> {
        ensure!(
            self.children.len() == self.keys.len() + 1,
            "invalid branch shape"
        );
        let mut page = header(INTERNAL, self.keys.len(), self.children[0])?;
        let mut out = &mut page[HEADER..];
        for (key, child) in self.keys.iter().zip(&self.children[1..]) {
            out.write_all(&key.to_le_bytes())?;
            out.write_all(&child.0.to_le_bytes())?;
        }
        pool.write(id, page)
    }
}

#[derive(Debug)]
pub(super) enum Node {
    Leaf(Leaf),
    Internal(Branch),
}

impl Node {
    pub fn read(pool: &mut BufferPool, id: PageId, order: usize) -> Result<Self> {
        ensure!(id.0 != 0, "invalid B+ tree page ID");
        Self::decode(&pool.read(id)?, order)
            .with_context(|| format!("corrupt B+ tree page {}", id.0))
    }

    pub(super) fn decode(page: &Page, order: usize) -> Result<Self> {
        let (count, link) = fields(page)?;
        ensure!(count < order && count <= CHUNK / 12, "invalid key count");
        let mut input = &page[HEADER..];
        match &page[..4] {
            tag if tag == LEAF => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    entries.push(Entry {
                        key: read_key(&mut input)?,
                        value: Payload::decode(&mut input)?,
                    });
                }
                ensure!(
                    entries.windows(2).all(|w| w[0].key < w[1].key),
                    "unsorted leaf keys"
                );
                Ok(Self::Leaf(Leaf {
                    entries,
                    next: link,
                }))
            }
            tag if tag == INTERNAL => {
                ensure!(count > 0 && link.0 != 0, "invalid internal page");
                let mut keys = Vec::with_capacity(count);
                let mut children = Vec::with_capacity(count + 1);
                children.push(link);
                for _ in 0..count {
                    keys.push(read_key(&mut input)?);
                    children.push(read_child(&mut input)?);
                }
                ensure!(
                    keys.windows(2).all(|w| w[0] < w[1]),
                    "unsorted separator keys"
                );
                Ok(Self::Internal(Branch { keys, children }))
            }
            _ => bail!("unknown node type"),
        }
    }

    pub fn save(&self, pool: &mut BufferPool, id: PageId) -> Result<()> {
        match self {
            Self::Leaf(leaf) => leaf.save(pool, id),
            Self::Internal(branch) => branch.save(pool, id),
        }
    }
}
