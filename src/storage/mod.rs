//! Fixed-size pages, LRU replacement and recoverable write-back.
mod catalog;
mod pager;
pub use pager::{Header, Pager};

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const PAGE_SIZE: usize = 4096;
pub const DEFAULT_CAPACITY: usize = 64;
pub type Page = [u8; PAGE_SIZE];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PageId(pub u32);

impl PageId {
    fn offset(self) -> u64 {
        u64::from(self.0) * PAGE_SIZE as u64
    }
}

struct Frame {
    id: PageId,
    data: Box<Page>,
    dirty: bool,
    used: u64,
}

#[derive(Debug, Serialize)]
pub struct FrameInfo {
    pub id: Option<PageId>,
    pub dirty: bool,
}

#[derive(Default, Debug, Serialize)]
pub struct PoolStats {
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
    pub disk_reads: u64,
    pub disk_writes: u64,
    pub evictions: u64,
    pub frames: Vec<FrameInfo>,
}

struct Undo {
    header: Header,
    original: HashMap<PageId, Box<Page>>,
}

//Evicted dirty frames go to a private scratch file, never to the committed image.
#[derive(Default)]
struct Spill {
    file: Option<File>,
    slots: HashMap<PageId, u64>,
}

impl Spill {
    fn write(&mut self, dir: &Path, id: PageId, data: &Page) -> Result<()> {
        if self.file.is_none() {
            self.file = Some(tempfile::tempfile_in(dir)?);
        }
        let file = self.file.as_mut().unwrap();
        let offset = self.slots.len() as u64 * PAGE_SIZE as u64;
        let pos = self.slots.get(&id).copied().unwrap_or(offset);
        file.seek(SeekFrom::Start(pos))?;
        file.write_all(data)?;
        self.slots.insert(id, pos);
        Ok(())
    }

    fn read(&mut self, id: PageId) -> Result<Page> {
        let f = self.file.as_mut().unwrap();
        f.seek(SeekFrom::Start(self.slots[&id]))?;
        let mut page = [0; PAGE_SIZE];
        f.read_exact(&mut page)?;
        Ok(page)
    }
}

pub struct BufferPool {
    pager: Pager,
    frames: Vec<Option<Frame>>,
    index: HashMap<PageId, usize>,
    tick: u64,
    counters: PoolStats,
    undo: Option<Undo>,
    spill: Spill,
    changed: bool,
    published: bool,
}

impl BufferPool {
    pub fn open(path: impl AsRef<Path>, capacity: usize) -> Result<Self> {
        ensure!(
            (1..=65536).contains(&capacity),
            "cache size must be 1..=65536"
        );
        Ok(Self {
            pager: Pager::open(path)?,
            frames: (0..capacity).map(|_| None).collect(),
            index: HashMap::new(),
            tick: 0,
            counters: PoolStats::default(),
            undo: None,
            spill: Spill::default(),
            changed: false,
            published: false,
        })
    }

    pub fn header(&self) -> Header {
        self.pager.header()
    }
    pub fn path(&self) -> &Path {
        self.pager.path()
    }
    pub fn disk_reads(&self) -> u64 {
        self.counters.disk_reads
    }
    pub fn stats(&self) -> PoolStats {
        let c = &self.counters;
        PoolStats {
            capacity: self.frames.len(),
            hits: c.hits,
            misses: c.misses,
            hit_rate: c.hits as f64 / (c.hits + c.misses).max(1) as f64,
            disk_reads: c.disk_reads,
            disk_writes: c.disk_writes,
            evictions: c.evictions,
            frames: self
                .frames
                .iter()
                .map(|f| FrameInfo {
                    id: f.as_ref().map(|x| x.id),
                    dirty: f.as_ref().is_some_and(|x| x.dirty),
                })
                .collect(),
        }
    }

    fn validate(&self, id: PageId) -> Result<()> {
        ensure!(
            id.0 != 0 && id.0 < self.pager.header.pages,
            "invalid page id {}",
            id.0
        );
        Ok(())
    }

    fn slot(&mut self, id: PageId, blank: bool) -> Result<usize> {
        self.validate(id)?;
        self.tick += 1;
        if let Some(&i) = self.index.get(&id) {
            self.counters.hits += 1;
            self.frames[i].as_mut().unwrap().used = self.tick;
            return Ok(i);
        }
        self.counters.misses += 1;
        let i = self
            .frames
            .iter()
            .position(Option::is_none)
            .unwrap_or_else(|| {
                self.frames
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, f)| f.as_ref().unwrap().used)
                    .unwrap()
                    .0
            });
        let spilled = self.spill.slots.contains_key(&id);
        let data = if blank {
            [0; PAGE_SIZE]
        } else {
            self.counters.disk_reads += 1;
            if spilled {
                self.spill.read(id)?
            } else {
                self.pager.read(id)?
            }
        };
        if let Some(f) = &self.frames[i] {
            if f.dirty {
                self.spill.write(self.pager.directory(), f.id, &f.data)?;
                self.counters.disk_writes += 1;
            }
            self.index.remove(&f.id);
            self.counters.evictions += 1;
        }
        self.frames[i] = Some(Frame {
            id,
            data: Box::new(data),
            dirty: spilled,
            used: self.tick,
        });
        self.index.insert(id, i);
        Ok(i)
    }

    pub fn read(&mut self, id: PageId) -> Result<Page> {
        let i = self.slot(id, false)?;
        Ok(*self.frames[i].as_ref().unwrap().data)
    }

    pub fn write(&mut self, id: PageId, page: Page) -> Result<()> {
        let capture = self
            .undo
            .as_ref()
            .is_some_and(|u| id.0 < u.header.pages && !u.original.contains_key(&id));
        let i = self.slot(id, !capture)?;
        let frame = self.frames[i].as_mut().unwrap();
        if capture {
            self.undo
                .as_mut()
                .unwrap()
                .original
                .insert(id, frame.data.clone());
        }
        *frame.data = page;
        frame.dirty = true;
        self.changed = true;
        Ok(())
    }

    pub fn allocate(&mut self) -> Result<PageId> {
        let h = self.pager.header;
        let id = if h.free.0 != 0 {
            let p = self.read(h.free)?;
            ensure!(&p[..4] == b"FREE", "broken free page chain");
            let next = PageId(pager::word(&p, 4));
            ensure!(next.0 < h.pages && next != h.free, "invalid free page link");
            self.pager.header.free = next;
            h.free
        } else {
            self.pager.header.pages = h
                .pages
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("page limit reached"))?;
            PageId(h.pages)
        };
        self.write(id, [0; PAGE_SIZE])?;
        Ok(id)
    }

    pub fn free(&mut self, id: PageId) -> Result<()> {
        ensure!(
            &self.read(id)?[..4] != b"FREE",
            "page {} already freed",
            id.0
        );
        let mut data = [0; PAGE_SIZE];
        data[..4].copy_from_slice(b"FREE");
        data[4..8].copy_from_slice(&self.pager.header.free.0.to_le_bytes());
        self.write(id, data)?;
        self.pager.header.free = id;
        Ok(())
    }

    pub fn begin(&mut self) -> Result<()> {
        ensure!(self.undo.is_none(), "nested statements are unsupported");
        self.undo = Some(Undo {
            header: self.header(),
            original: HashMap::new(),
        });
        Ok(())
    }

    pub fn commit(&mut self) -> Result<()> {
        ensure!(self.undo.take().is_some(), "no active statement");
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        let undo = self
            .undo
            .take()
            .ok_or_else(|| anyhow::anyhow!("no active statement"))?;
        self.pager.header = undo.header;
        for slot in &mut self.frames {
            if let Some(f) = slot {
                if f.id.0 >= undo.header.pages {
                    self.index.remove(&f.id);
                    *slot = None;
                }
            }
        }
        //Keep scratch offsets stable. A rolled-back page number can be reused.
        for (id, data) in undo.original {
            self.write(id, *data)?;
        }
        Ok(())
    }

    ///Make committed changes recoverable without changing the cache's dirty flags.
    pub fn persist(&mut self) -> Result<()> {
        ensure!(self.undo.is_none(), "statement is still active");
        if !self.changed {
            return Ok(());
        }
        let mut ids: Vec<_> = self
            .spill
            .slots
            .keys()
            .copied()
            .filter(|id| id.0 < self.pager.header.pages && !self.index.contains_key(id))
            .collect();
        ids.sort_unstable();
        let resident = self.frames.iter().flatten().filter(|f| f.dirty);
        let count = ids.len() + resident.clone().count();
        self.counters.disk_reads += ids.len() as u64;
        let spilled = ids.into_iter().map(|id| Ok((id, self.spill.read(id)?)));
        self.pager
            .publish(spilled.chain(resident.map(|f| Ok((f.id, *f.data)))), count)?;
        self.counters.disk_writes += count as u64;
        self.published = true;
        self.changed = false;
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        self.persist()?;
        if self.published {
            self.counters.disk_writes += self.pager.apply()?;
            self.published = false;
            self.spill = Spill::default();
            for frame in self.frames.iter_mut().flatten() {
                frame.dirty = false;
            }
        }
        Ok(())
    }
    pub fn flush(&mut self) -> Result<()> {
        self.checkpoint()
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        if self.undo.is_some() && self.rollback().is_err() {
            return;
        }
        let _ = self.checkpoint();
    }
}
