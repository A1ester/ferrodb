//! Build dense leaves in key order, then balanced parent levels bottom up.
use super::page::{Branch, Entry, Leaf, Payload, HEADER};
use super::secondary_page::{Key, Node};
use crate::storage::{BufferPool, PageId, PAGE_SIZE};
use anyhow::{ensure, Context, Result};

fn widths(count: usize, cap: usize) -> impl Iterator<Item = usize> {
    let chunks = count.div_ceil(cap).max(1);
    (0..chunks).map(move |i| count / chunks + usize::from(i < count % chunks))
}

fn parents<K: Clone>(
    pool: &mut BufferPool,
    order: usize,
    mut level: Vec<(K, PageId)>,
    save: impl Fn(&mut BufferPool, PageId, Vec<K>, Vec<PageId>) -> Result<()>,
) -> Result<PageId> {
    while level.len() > 1 {
        let mut next = vec![];
        let mut offset = 0;
        for width in widths(level.len(), order) {
            let block = &level[offset..offset + width];
            let id = pool.allocate()?;
            save(
                pool,
                id,
                block[1..].iter().map(|(k, _)| k.clone()).collect(),
                block.iter().map(|(_, p)| *p).collect(),
            )?;
            next.push((block[0].0.clone(), id));
            offset += width;
        }
        level = next;
    }
    Ok(level[0].1)
}

pub(crate) fn primary(
    pool: &mut BufferPool,
    order: usize,
    input: impl Iterator<Item = Result<(i64, Vec<u8>)>>,
) -> Result<PageId> {
    let mut level = vec![];
    let mut pending: Option<Leaf> = None;
    let mut leaf = Leaf {
        entries: vec![],
        next: PageId(0),
    };
    let mut id = pool.allocate()?;
    for item in input {
        let (key, bytes) = item?;
        let entry = Entry {
            key,
            value: Payload::store(pool, bytes)?,
        };
        if leaf.entries.len() == order - 1 || leaf.bytes() + entry.size() > PAGE_SIZE - HEADER {
            if let Some(mut previous) = pending.take() {
                let next = pool.allocate()?;
                previous.next = next;
                previous.save(pool, id)?;
                level.push((previous.entries[0].key, id));
                id = next;
            }
            pending = Some(leaf);
            leaf = Leaf {
                entries: vec![],
                next: PageId(0),
            };
        }
        leaf.entries.push(entry);
    }
    if let Some(mut prev) = pending {
        prev.entries.append(&mut leaf.entries);
        leaf.entries = prev.entries.split_off(prev.split_point(order)?);
        let next = pool.allocate()?;
        prev.next = next;
        prev.save(pool, id)?;
        level.push((prev.entries[0].key, id));
        id = next;
    }
    leaf.save(pool, id)?;
    level.push((leaf.entries.first().map_or(0, |e| e.key), id));
    parents(pool, order, level, |pool, id, keys, children| {
        Branch { keys, children }.save(pool, id)
    })
}

pub(crate) fn secondary(
    pool: &mut BufferPool,
    order: usize,
    count: usize,
    mut input: impl Iterator<Item = Result<Vec<u8>>>,
) -> Result<PageId> {
    let mut level = vec![];
    let mut id = pool.allocate()?;
    let mut previous: Option<Vec<u8>> = None;
    let mut sizes = widths(count, order - 1).peekable();
    while let Some(width) = sizes.next() {
        let mut keys = Vec::with_capacity(width);
        for _ in 0..width {
            let bytes = input.next().context("short secondary input")??;
            ensure!(
                previous.as_ref().is_none_or(|old| old < &bytes),
                "invalid secondary tuple order"
            );
            keys.push(Key::new(pool, bytes.clone(), order)?);
            previous = Some(bytes);
        }
        let next = if sizes.peek().is_some() {
            pool.allocate()?
        } else {
            PageId(0)
        };
        if let Some(first) = keys.first() {
            level.push((first.clone(), id));
        }
        Node {
            keys,
            children: vec![],
            next,
        }
        .save(pool, id, order)?;
        if next.0 != 0 {
            id = next;
        }
    }
    ensure!(input.next().transpose()?.is_none(), "extra secondary tuple");
    if count == 0 {
        return Ok(id);
    }
    parents(pool, order, level, |pool, id, keys, children| {
        Node {
            keys,
            children,
            next: PageId(0),
        }
        .save(pool, id, order)
    })
}
