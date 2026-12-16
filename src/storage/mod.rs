//! Fixed-size pages, LRU replacement and recoverable write-back.
mod catalog;
mod pager;
mod snapshot;
mod wal;
use pager::Backing;
pub use pager::{Header, Pager};
pub use snapshot::Snapshot;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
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

//Prior versions live in the committed WAL index or the checkpoint file.
//Undo only needs to discard private images and restore the old header.
struct Undo {
    header: Header,
    tx_id: u64,
}

#[derive(Default)]
struct Trace {
    seen: HashSet<PageId>,
    order: Vec<u32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Health {
    Healthy,
    Faulted,
}

const WAL_LIMIT: u64 = 8 * 1024 * 1024;
const DIRTY_LIMIT: usize = 1024;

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
    generation: Arc<()>,
    pending: Option<Arc<()>>,
    frames: Vec<Option<Frame>>,
    index: HashMap<PageId, usize>,
    tick: u64,
    counters: PoolStats,
    undo: Option<Undo>,
    spill: Spill,
    changed: HashSet<PageId>,
    health: Health,
    reason: Option<String>,
    trace: Option<Trace>,
    wal_limit: u64,
    dirty_limit: usize,
}

impl BufferPool {
    pub fn open(path: impl AsRef<Path>, capacity: usize) -> Result<Self> {
        ensure!(
            (1..=65536).contains(&capacity),
            "cache size must be 1..=65536"
        );
        Ok(Self::with_pager(Pager::open(path)?, capacity))
    }

    fn with_pager(pager: Pager, capacity: usize) -> Self {
        Self {
            pager,
            generation: Arc::new(()),
            pending: None,
            frames: (0..capacity).map(|_| None).collect(),
            index: HashMap::new(),
            tick: 0,
            counters: PoolStats::default(),
            undo: None,
            spill: Spill::default(),
            changed: HashSet::new(),
            health: Health::Healthy,
            reason: None,
            trace: None,
            wal_limit: WAL_LIMIT,
            dirty_limit: DIRTY_LIMIT,
        }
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

    fn attached(&self) -> Result<()> {
        if let Backing::Branch(snap) = &self.pager.backing {
            ensure!(snap.pinned(), "session has no active snapshot");
        }
        Ok(())
    }

    fn writable(&self) -> Result<()> {
        ensure!(
            !matches!(self.pager.backing, Backing::Branch(_)) || self.in_transaction(),
            "private writes require an active transaction"
        );
        Ok(())
    }

    fn validate(&self, id: PageId) -> Result<()> {
        self.attached()?;
        ensure!(
            id.0 != 0 && id.0 < self.pager.header.pages,
            "invalid page id {}",
            id.0
        );
        Ok(())
    }

    fn slot(&mut self, id: PageId, blank: bool) -> Result<usize> {
        self.healthy()?;
        self.validate(id)?;
        if let Some(trace) = &mut self.trace {
            if trace.seen.insert(id) {
                trace.order.push(id.0);
            }
        }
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
            if f.dirty && self.changed.contains(&f.id) {
                self.spill.write(self.pager.directory(), f.id, &f.data)?;
                self.counters.disk_writes += 1;
            }
            self.index.remove(&f.id);
            self.counters.evictions += 1;
        }
        self.frames[i] = Some(Frame {
            id,
            data: Box::new(data),
            dirty: spilled || self.page_lsn(id).is_some(),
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
        self.writable()?;
        let i = self.slot(id, true)?;
        let frame = self.frames[i].as_mut().unwrap();
        *frame.data = page;
        frame.dirty = true;
        self.pending = None;
        self.changed.insert(id);
        Ok(())
    }

    //Only the WAL commit installs this shorter logical file. A failed build
    //can always restore the prior header and reload the previous disk pages.
    pub(crate) fn reset_layout(&mut self) -> Result<()> {
        self.healthy()?;
        ensure!(
            self.in_transaction() && self.changed.is_empty(),
            "expected empty rebuild transaction"
        );
        self.pager.writer()?;
        self.frames.fill_with(|| None);
        self.index.clear();
        self.pager.header.pages = 1;
        self.pager.header.free = PageId(0);
        self.pager.header.catalog = PageId(0);
        Ok(())
    }
    pub fn allocate(&mut self) -> Result<PageId> {
        self.writable()?;
        self.healthy()?;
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

    pub fn in_transaction(&self) -> bool {
        self.undo.is_some()
    }
    pub fn is_faulted(&self) -> bool {
        self.health == Health::Faulted
    }
    fn healthy(&self) -> Result<()> {
        ensure!(
            !self.is_faulted(),
            "database faulted, reopen to recover: {}",
            self.reason.as_deref().unwrap_or_default()
        );
        Ok(())
    }
    fn fence<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(ref e) = result {
            self.health = Health::Faulted;
            self.reason = Some(format!("{e:#}"));
        }
        result
    }
    pub fn start_trace(&mut self) {
        self.trace = Some(Trace::default());
    }
    pub fn finish_trace(&mut self) -> Vec<u32> {
        self.trace.take().map_or_else(Vec::new, |trace| trace.order)
    }
    pub fn page_visits(&self) -> u64 {
        self.tick
    }
    pub fn page_lsn(&self, id: PageId) -> Option<u64> {
        if id.0 == 0 {
            Some(self.header().checkpoint_lsn)
        } else {
            match &self.pager.backing {
                Backing::Writer(_, wal) => wal.page_lsn(id),
                Backing::Branch(snap) => snap.page_lsn(id),
            }
        }
    }
    pub fn is_dirty(&self, id: PageId) -> bool {
        if id.0 == 0 {
            return !self.changed.is_empty()
                || match &self.pager.backing {
                    Backing::Writer(_, wal) => wal.dirty_pages() != 0,
                    Backing::Branch(snap) => snap.dirty_pages() != 0,
                };
        }
        self.changed.contains(&id) || self.page_lsn(id).is_some()
    }

    ///Read the current logical image without touching the LRU clock or counters.
    pub fn peek(&mut self, id: PageId) -> Result<Page> {
        self.attached()?;
        self.healthy()?;
        if id.0 == 0 {
            return Ok(self.header().encode());
        }
        self.validate(id)?;
        if let Some(&i) = self.index.get(&id) {
            return Ok(*self.frames[i].as_ref().unwrap().data);
        }
        if self.spill.slots.contains_key(&id) {
            return self.spill.read(id);
        }
        self.pager.read(id)
    }
    pub fn wal_status(&self) -> serde_json::Value {
        let state = if self.is_faulted() {
            "faulted"
        } else if self.in_transaction() {
            "active"
        } else {
            "idle"
        };
        let wal = match &self.pager.backing {
            Backing::Writer(_, wal) => wal,
            Backing::Branch(snap) => {
                let mut info = snap.wal_status();
                info["state"] = state.into();
                info["tx_id"] = self.undo.as_ref().map(|u| u.tx_id).into();
                return info;
            }
        };
        let db_uuid = self.header().db_uuid.map(|b| format!("{b:02x}")).concat();
        serde_json::json!({"state":state,"tx_id":self.undo.as_ref().map(|u|u.tx_id),
            "lsn":wal.lsn,"checkpoint_lsn":self.header().checkpoint_lsn,
            "wal_bytes":wal.bytes(),"events":wal.events,"db_uuid":db_uuid,"fault":self.reason,
            "dirty_pages":wal.dirty_pages(),"wal_limit":self.wal_limit,"dirty_limit":self.dirty_limit})
    }
    pub fn set_checkpoint_limits(&mut self, bytes: u64, pages: usize) -> Result<()> {
        ensure!(bytes > 0 && pages > 0, "checkpoint limits must be positive");
        self.wal_limit = bytes;
        self.dirty_limit = pages;
        Ok(())
    }
    pub fn begin(&mut self) -> Result<()> {
        self.attached()?;
        self.healthy()?;
        ensure!(
            !self.in_transaction(),
            "nested transactions are unsupported"
        );
        self.persist()?;
        let tx_id = match &mut self.pager.backing {
            Backing::Writer(_, wal) => {
                let start = wal.begin();
                self.fence(start)?
            }
            Backing::Branch(_) => 0,
        };
        self.undo = Some(Undo {
            header: self.header(),
            tx_id,
        });
        Ok(())
    }
    fn publish(&mut self, tx_id: u64) -> Result<()> {
        self.pager.writer()?.check_length()?;
        let mut ids: Vec<_> = self.changed.iter().copied().collect();
        ids.sort_unstable();
        for id in ids {
            if !self.index.contains_key(&id) {
                self.counters.disk_reads += 1;
            }
            let page = self.peek(id)?;
            self.pager.writer()?.page(tx_id, id, &page)?;
            self.counters.disk_writes += 1;
        }
        let header = self.header();
        self.pager.writer()?.commit(tx_id, header)?;
        if !self.changed.is_empty() {
            self.generation = self.pending.take().unwrap_or_default();
        }
        self.undo = None;
        self.changed.clear();
        self.spill = Spill::default();
        Ok(())
    }
    pub fn commit(&mut self) -> Result<()> {
        self.healthy()?;
        let tx = self.undo.as_ref().context("no active transaction")?.tx_id;
        self.pager.writer()?;
        let result = self.publish(tx);
        self.fence(result)?;
        self.auto_checkpoint();
        Ok(())
    }
    pub fn rollback(&mut self) -> Result<()> {
        self.healthy()?;
        let u = self.undo.as_ref().context("no active transaction")?;
        self.pager.header = u.header;
        for id in &self.changed {
            if let Some(i) = self.index.remove(id) {
                self.frames[i] = None;
            }
        }
        self.spill = Spill::default();
        if let Backing::Writer(_, wal) = &mut self.pager.backing {
            let result = wal.rollback(u.tx_id);
            self.fence(result)?;
        }
        self.pending = None;
        self.changed.clear();
        self.undo = None;
        self.auto_checkpoint();
        Ok(())
    }

    ///Publish raw page API writes. SQL callers use explicit begin/commit.
    pub fn persist(&mut self) -> Result<()> {
        self.healthy()?;
        ensure!(!self.in_transaction(), "transaction is still active");
        if self.changed.is_empty() {
            return Ok(());
        }
        let result = self.pager.writer()?.begin().and_then(|tx| self.publish(tx));
        self.fence(result)?;
        self.auto_checkpoint();
        Ok(())
    }
    fn auto_checkpoint(&mut self) {
        let Backing::Writer(_, wal) = &self.pager.backing else {
            return;
        };
        if wal.bytes() >= self.wal_limit || wal.dirty_pages() >= self.dirty_limit {
            //A durable COMMIT remains successful even if later maintenance fails.
            let _ = self.apply();
        }
    }
    fn apply(&mut self) -> Result<()> {
        self.healthy()?;
        let result = self.pager.checkpoint();
        self.counters.disk_writes += self.fence(result)?;
        for f in self.frames.iter_mut().flatten() {
            f.dirty = false;
        }
        Ok(())
    }
    pub fn checkpoint(&mut self) -> Result<()> {
        self.persist()?;
        if matches!(self.pager.backing, Backing::Branch(_)) {
            return Ok(());
        }
        self.apply()
    }
    pub fn flush(&mut self) -> Result<()> {
        self.checkpoint()
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        if self.is_faulted() || matches!(self.pager.backing, Backing::Branch(_)) {
            return;
        }
        if self.in_transaction() && self.rollback().is_err() {
            return;
        }
        let _ = self.checkpoint();
    }
}

#[cfg(test)]
mod compact_test {
    use super::*;
    #[test]
    fn redo_shorter_image_before_and_after_physical_truncate() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("pack.db");
        let mut pool = BufferPool::open(&path, 1)?;
        for _ in 0..10 {
            pool.allocate()?;
        }
        pool.checkpoint()?;
        let mut original = vec![];
        for id in 0..pool.header().pages {
            original.extend(pool.peek(PageId(id))?);
        }
        pool.begin()?;
        pool.reset_layout()?;
        let id = pool.allocate()?;
        pool.write(id, [41; PAGE_SIZE])?;
        pool.commit()?;
        let wal = std::fs::read(path.with_extension("db.wal"))?;
        drop(pool);
        for n in [original.len(), 2 * PAGE_SIZE] {
            std::fs::write(&path, &original[..n])?;
            std::fs::write(path.with_extension("db.wal"), &wal)?;
            let mut recovered = BufferPool::open(&path, 1)?;
            assert_eq!(recovered.header().pages, 2);
            assert_eq!(recovered.read(id)?, [41; PAGE_SIZE]);
            assert_eq!(path.metadata()?.len(), (2 * PAGE_SIZE) as u64);
        }
        Ok(())
    }
}
