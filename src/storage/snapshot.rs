//! Process-local, immutable page generations. Only the writer owns the durable
//! file and WAL. Sessions hold references to scratch slots, never to WAL offsets.
use super::{wal, Backing, BufferPool, Header, Page, PageId, Pager, PAGE_SIZE};
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

struct FileSlots {
    file: File,
    next: u64,
    free: Vec<u64>,
}
type Arena = Arc<Mutex<FileSlots>>;

struct Slot {
    arena: Arena,
    offset: u64,
    checksum: u32,
}

impl Drop for Slot {
    fn drop(&mut self) {
        //A slot is unreachable from all pinned generations at the last drop.
        if let Ok(mut file) = self.arena.lock() {
            file.free.push(self.offset);
        }
    }
}

impl Slot {
    fn save(arena: &Arena, page: &Page) -> Result<Arc<Self>> {
        let checksum = wal::crc32(page);
        let mut store = arena
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot store unavailable"))?;
        let offset = if let Some(reused) = store.free.pop() {
            reused
        } else {
            let raw = store.next;
            store.next = raw
                .checked_add(PAGE_SIZE as u64)
                .context("snapshot store full")?;
            raw
        };
        if let Err(error) = store
            .file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| store.file.write_all(page))
        {
            store.free.push(offset);
            return Err(error.into());
        }
        Ok(Arc::new(Self {
            arena: Arc::clone(arena),
            offset,
            checksum,
        }))
    }
    fn load(&self) -> Result<Page> {
        let mut out = [0; PAGE_SIZE];
        {
            let mut store = self
                .arena
                .lock()
                .map_err(|_| anyhow::anyhow!("snapshot store unavailable"))?;
            store.file.seek(SeekFrom::Start(self.offset))?;
            store.file.read_exact(&mut out)?;
        }
        ensure!(
            wal::crc32(&out) == self.checksum,
            "snapshot page CRC32 mismatch"
        );
        Ok(out)
    }
}

//Cloning a read view is O(1). A new generation copies the small directory
//and only those blocks of slot pointers that contain a modified page.
const BLOCK: usize = 256;
type Block = Vec<Arc<Slot>>;
#[derive(Clone)]
struct Pages {
    arena: Arena,
    blocks: Vec<Arc<Block>>,
}
impl Pages {
    fn get(&self, id: PageId) -> Option<&Arc<Slot>> {
        let index = id.0.checked_sub(1)? as usize;
        self.blocks.get(index / BLOCK)?.get(index % BLOCK)
    }
    fn replace(&mut self, id: PageId, image: &Page) -> Result<()> {
        let index =
            id.0.checked_sub(1)
                .context("page zero belongs to the header")? as usize;
        if index / BLOCK == self.blocks.len() {
            self.blocks.push(Arc::new(Vec::new()));
        }
        let block = Arc::make_mut(
            self.blocks
                .get_mut(index / BLOCK)
                .context("snapshot page gap")?,
        );
        let slot = Slot::save(&self.arena, image)?;
        if index % BLOCK == block.len() {
            block.push(slot);
        } else {
            *block.get_mut(index % BLOCK).context("snapshot slot gap")? = slot;
        }
        Ok(())
    }
}

struct Journal {
    lsns: BTreeMap<PageId, u64>,
    events: VecDeque<wal::Event>,
    lsn: u64,
    bytes: u64,
    wal_limit: u64,
    dirty_limit: usize,
}

impl Journal {
    fn capture(pool: &BufferPool, wal: &wal::Wal) -> Arc<Self> {
        Arc::new(Self {
            lsns: wal.lsns(),
            events: wal.events.clone(),
            lsn: wal.lsn,
            bytes: wal.bytes(),
            wal_limit: pool.wal_limit,
            dirty_limit: pool.dirty_limit,
        })
    }
}

#[derive(Clone)]
enum View {
    Pinned(Arc<Pages>),
    Detached(Arc<BTreeMap<PageId, Weak<Slot>>>),
}

///Immutable page image shared by independent read views.
#[derive(Clone)]
pub struct Snapshot {
    path: Arc<PathBuf>,
    header: Header,
    generation: Arc<()>,
    view: View,
    journal: Arc<Journal>,
}

impl Snapshot {
    pub fn header(&self) -> Header {
        self.header
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    ///Synchronize inspection metadata after a successful writer commit or checkpoint.
    ///An older generation retains the exact metadata captured with its pages.
    pub fn refresh(&mut self, pool: &BufferPool) {
        if let Backing::Writer(_, wal) = &pool.pager.backing {
            if Arc::ptr_eq(&pool.generation, &self.generation)
                && !pool.in_transaction()
                && pool.changed.is_empty()
            {
                self.header = pool.header();
                self.journal = Journal::capture(pool, wal);
            }
        }
    }
    pub(super) fn pinned(&self) -> bool {
        matches!(self.view, View::Pinned(_))
    }
    fn pages(&self) -> Result<&Arc<Pages>> {
        match &self.view {
            View::Pinned(pages) => Ok(pages),
            View::Detached(_) => anyhow::bail!("session has no active snapshot"),
        }
    }
    pub(super) fn read(&self, id: PageId) -> Result<Page> {
        self.pages()?
            .get(id)
            .context("missing snapshot page")?
            .load()
    }
    pub(super) fn page_lsn(&self, id: PageId) -> Option<u64> {
        self.journal.lsns.get(&id).copied()
    }
    pub(super) fn dirty_pages(&self) -> usize {
        self.journal.lsns.len()
    }
    pub(super) fn wal_status(&self) -> serde_json::Value {
        let meta = &self.journal;
        let db_uuid = self.header.db_uuid.map(|b| format!("{b:02x}")).concat();
        serde_json::json!({"lsn":meta.lsn,"checkpoint_lsn":self.header.checkpoint_lsn,
            "wal_bytes":meta.bytes,"events":meta.events,"db_uuid":db_uuid,"fault":null,
            "dirty_pages":meta.lsns.len(),"wal_limit":meta.wal_limit,"dirty_limit":meta.dirty_limit})
    }

    fn same_slot(&self, id: PageId, next: &Pages) -> bool {
        let Some(page) = next.get(id) else {
            return false;
        };
        match &self.view {
            View::Pinned(pages) => pages.get(id).is_some_and(|old| Arc::ptr_eq(old, page)),
            View::Detached(weak) => weak
                .get(&id)
                .is_some_and(|old| old.ptr_eq(&Arc::downgrade(page))),
        }
    }
}

impl BufferPool {
    ///Capture a writer image before committing. Publish only after its WAL sync.
    ///A failure or rollback invalidates the pending generation identity.
    pub fn snapshot(&mut self, previous: Option<&Snapshot>) -> Result<Snapshot> {
        self.healthy()?;
        let header = self.header();
        header.validate()?;
        let Backing::Writer(_, wal) = &self.pager.backing else {
            anyhow::bail!("snapshot requires a writer")
        };
        let journal = Journal::capture(self, wal);
        let pages = if let Some(old) = previous {
            ensure!(
                Arc::ptr_eq(&self.generation, &old.generation) && old.header.pages <= header.pages,
                "stale or foreign parent snapshot"
            );
            let mut pages = old.pages()?.clone();
            let mut changed: Vec<_> = self.changed.iter().copied().collect();
            changed.sort_unstable();
            for id in changed {
                Arc::make_mut(&mut pages).replace(id, &self.peek(id)?)?;
            }
            pages
        } else {
            let arena = Arc::new(Mutex::new(FileSlots {
                file: tempfile::tempfile_in(self.pager.directory())?,
                next: 0,
                free: Vec::new(),
            }));
            let mut pages = Pages {
                arena,
                blocks: vec![],
            };
            for n in 1..header.pages {
                let id = PageId(n);
                pages.replace(id, &self.peek(id)?)?;
            }
            Arc::new(pages)
        };
        ensure!(
            header.pages == 1 || pages.get(PageId(header.pages - 1)).is_some(),
            "incomplete page generation"
        );
        let generation = if self.changed.is_empty() {
            self.generation.clone()
        } else {
            self.pending.get_or_insert_default().clone()
        };
        Ok(Snapshot {
            path: Arc::new(self.path().to_owned()),
            header,
            generation,
            view: View::Pinned(pages),
            journal,
        })
    }

    ///Open a private cache and spill area over an immutable generation.
    pub fn branch(snapshot: &Snapshot, capacity: usize) -> Result<Self> {
        snapshot.pages()?;
        ensure!(
            (1..=65536).contains(&capacity),
            "cache size must be 1..=65536"
        );
        Ok(Self::with_pager(Pager::branch(snapshot), capacity))
    }

    ///Drop page pins while idle. Weak slot identities let the next rebase
    ///retain only frames proven to hold the same immutable page image.
    pub fn detach(&mut self) {
        if self.in_transaction() || !self.changed.is_empty() {
            return;
        }
        if let Backing::Branch(snap) = &mut self.pager.backing {
            if let View::Pinned(pages) = &snap.view {
                let slots = self
                    .index
                    .keys()
                    .filter_map(|id| Some((*id, Arc::downgrade(pages.get(*id)?))))
                    .collect();
                snap.view = View::Detached(Arc::new(slots));
            }
        }
    }

    pub fn rebase(&mut self, snapshot: &Snapshot) -> Result<()> {
        self.healthy()?;
        ensure!(
            !self.in_transaction() && self.changed.is_empty(),
            "branch still has private writes"
        );
        let Backing::Branch(old) = &self.pager.backing else {
            anyhow::bail!("cannot rebase writer")
        };
        ensure!(
            old.header.db_uuid == snapshot.header.db_uuid,
            "foreign read view"
        );
        let pages = snapshot.pages()?;
        for slot in &mut self.frames {
            if let Some(frame) = slot {
                if old.same_slot(frame.id, pages) {
                    frame.dirty = snapshot.page_lsn(frame.id).is_some();
                } else {
                    self.index.remove(&frame.id);
                    *slot = None;
                }
            }
        }
        self.pager = Pager::branch(snapshot);
        Ok(())
    }

    ///Copy the write set of a current branch into an empty writer transaction.
    ///A stale writer must merge by logical row identity at the SQL layer.
    pub fn install_branch(&mut self, branch: &mut Self) -> Result<()> {
        self.healthy()?;
        branch.healthy()?;
        ensure!(
            matches!(self.pager.backing, Backing::Writer(..))
                && self.in_transaction()
                && self.changed.is_empty(),
            "expected empty writer transaction"
        );
        let Backing::Branch(base) = &branch.pager.backing else {
            anyhow::bail!("expected private branch")
        };
        ensure!(
            branch.in_transaction() && Arc::ptr_eq(&self.generation, &base.generation),
            "stale or inactive branch"
        );
        let header = branch.header();
        header.validate()?;
        ensure!(
            header.db_uuid == self.header().db_uuid && header.pages >= self.header().pages,
            "invalid branch header"
        );
        self.pager.header.catalog = header.catalog;
        self.pager.header.free = header.free;
        self.pager.header.pages = header.pages;
        let mut ids: Vec<_> = branch.changed.iter().copied().collect();
        ids.sort_unstable();
        for id in ids {
            self.write(id, branch.peek(id)?)?;
        }
        Ok(())
    }
}
