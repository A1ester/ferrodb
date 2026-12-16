//! Single-writer, full-page redo. Only a synced commit installs new offsets.
use super::{pager::word, Header, Page, PageId, PAGE_SIZE};
use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const PREFIX: usize = 52;
const MAGIC: &[u8; 4] = b"FW02";
const HISTORY: usize = 128;

//IEEE CRC-32, reflected polynomial, all-ones initial and final XOR.
const fn table() -> [u32; 256] {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut x = i as u32;
        let mut k = 0;
        while k < 8 {
            x = if x & 1 != 0 {
                (x >> 1) ^ 0xedb88320
            } else {
                x >> 1
            };
            k += 1;
        }
        t[i] = x;
        i += 1;
    }
    t
}
const CRC: [u32; 256] = table();
pub(super) fn crc32(bytes: &[u8]) -> u32 {
    extend_crc(0, bytes)
}
fn extend_crc(seed: u32, bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!seed, |state, &b| {
        CRC[(state as u8 ^ b) as usize] ^ (state >> 8)
    })
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(u32)]
enum Kind {
    Begin = 1,
    PageWrite,
    Commit,
    Rollback,
    Checkpoint,
}
impl Kind {
    fn decode(x: u32) -> Result<Self> {
        Ok(match x {
            1 => Self::Begin,
            2 => Self::PageWrite,
            3 => Self::Commit,
            4 => Self::Rollback,
            5 => Self::Checkpoint,
            _ => bail!("invalid WAL record type"),
        })
    }
    fn length(self) -> usize {
        match self {
            Self::PageWrite => PAGE_SIZE,
            Self::Commit => 12,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Event {
    lsn: u64,
    tx_id: u64,
    kind: Kind,
    page_id: Option<PageId>,
}
#[derive(Clone, Copy)]
struct Location {
    offset: u64,
    crc: u32,
    seed: u32,
    lsn: u64,
}
type Index = BTreeMap<PageId, Location>;

pub(super) struct Wal {
    file: File,
    path: PathBuf,
    base: Header,
    length: u64,
    pub lsn: u64,
    pub events: VecDeque<Event>,
    committed: Index,
    staging: Index,
}

impl Wal {
    pub fn open(path: PathBuf, base: Header) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let length = file.metadata()?.len();
        Ok(Self {
            file,
            path,
            base,
            length,
            lsn: base.checkpoint_lsn,
            events: VecDeque::new(),
            committed: Index::new(),
            staging: Index::new(),
        })
    }
    pub fn bytes(&self) -> u64 {
        self.length
    }
    pub fn dirty_pages(&self) -> usize {
        self.committed.len()
    }
    pub(super) fn lsns(&self) -> BTreeMap<PageId, u64> {
        self.committed
            .iter()
            .map(|(&id, loc)| (id, loc.lsn))
            .collect()
    }
    pub fn page_lsn(&self, id: PageId) -> Option<u64> {
        self.committed.get(&id).map(|loc| loc.lsn)
    }
    pub fn read_page(&mut self, id: PageId) -> Result<Option<Page>> {
        self.committed
            .get(&id)
            .map(|&loc| read_image(&mut self.file, loc))
            .transpose()
    }
    fn remember(&mut self, e: Event) {
        if self.events.len() == HISTORY {
            self.events.pop_front();
        }
        self.events.push_back(e);
    }
    pub fn check_length(&self) -> Result<()> {
        ensure!(
            self.file.metadata()?.len() == self.length
                && self.path.metadata()?.len() == self.length,
            "WAL size changed outside the writer"
        );
        Ok(())
    }
    fn append(
        &mut self,
        kind: Kind,
        tx_id: u64,
        page_id: Option<PageId>,
        body: &[u8],
    ) -> Result<Location> {
        let lsn = self.lsn.checked_add(1).context("WAL sequence exhausted")?;
        let mut prefix = [0; PREFIX];
        prefix[..4].copy_from_slice(MAGIC);
        prefix[4..8].copy_from_slice(&(kind as u32).to_le_bytes());
        prefix[8..24].copy_from_slice(&self.base.db_uuid);
        prefix[24..32].copy_from_slice(&lsn.to_le_bytes());
        prefix[32..40].copy_from_slice(&tx_id.to_le_bytes());
        prefix[40..44].copy_from_slice(&page_id.unwrap_or(PageId(0)).0.to_le_bytes());
        prefix[44..48].copy_from_slice(&(body.len() as u32).to_le_bytes());
        let head_crc = crc32(&prefix[..48]);
        prefix[48..].copy_from_slice(&head_crc.to_le_bytes());
        let loc = Location {
            offset: self.length + PREFIX as u64,
            crc: extend_crc(head_crc, body),
            seed: head_crc,
            lsn,
        };
        self.file.seek(SeekFrom::Start(self.length))?;
        self.file.write_all(&prefix)?;
        self.file.write_all(body)?;
        self.file.write_all(&loc.crc.to_le_bytes())?;
        self.length = loc.offset + body.len() as u64 + 4;
        self.lsn = lsn;
        self.remember(Event {
            lsn,
            tx_id,
            kind,
            page_id,
        });
        Ok(loc)
    }
    pub fn begin(&mut self) -> Result<u64> {
        self.check_length()?;
        let id = self.lsn.checked_add(1).context("WAL sequence exhausted")?;
        self.append(Kind::Begin, id, None, &[])?;
        Ok(id)
    }
    pub fn page(&mut self, tx: u64, id: PageId, data: &Page) -> Result<()> {
        let loc = self.append(Kind::PageWrite, tx, Some(id), data)?;
        self.staging.insert(id, loc);
        Ok(())
    }
    pub fn commit(&mut self, tx: u64, header: Header) -> Result<()> {
        self.check_length()?;
        let end = self.length;
        let mut body = [0; 12];
        for (buf, v) in body.as_chunks_mut::<4>().0.iter_mut().zip([
            header.catalog.0,
            header.pages,
            header.free.0,
        ]) {
            buf.copy_from_slice(&v.to_le_bytes());
        }
        let result = self
            .append(Kind::Commit, tx, None, &body)
            .and_then(|_| Ok(self.file.sync_data()?));
        if let Err(e) = result {
            //Failure here leaves the writer fenced even if trimming succeeds.
            self.file
                .set_len(end)
                .and_then(|_| self.file.sync_data())
                .context("commit outcome unknown: reopen to recover")?;
            return Err(e);
        }
        if header.pages < self.base.pages {
            self.committed.retain(|k, _| k.0 < header.pages);
        }
        self.committed.extend(std::mem::take(&mut self.staging));
        Ok(())
    }
    pub fn rollback(&mut self, tx: u64) -> Result<()> {
        self.check_length()?;
        self.append(Kind::Rollback, tx, None, &[])?;
        self.staging.clear();
        Ok(())
    }
    pub fn checkpoint(&mut self) -> Result<()> {
        self.check_length()?;
        self.append(Kind::Checkpoint, 0, None, &[])?;
        self.file.sync_data()?;
        Ok(())
    }

    //Validate the entire log before touching the database. A short physical
    //tail is ignored, but a malformed complete prefix or body is fatal.
    fn scan(&mut self) -> Result<(Header, Index)> {
        self.check_length()?;
        self.file.rewind()?;
        let mut pos = 0;
        let mut result = self.base;
        let mut pages = Index::new();
        let mut staged = Index::new();
        let mut active = None;
        let mut previous: Option<u64> = None;
        self.events.clear();
        while self.length - pos >= PREFIX as u64 {
            let mut p = [0; PREFIX];
            self.file.read_exact(&mut p)?;
            ensure!(&p[..4] == MAGIC, "invalid WAL magic");
            ensure!(p[8..24] == self.base.db_uuid, "WAL database UUID mismatch");
            ensure!(word(&p, 48) == crc32(&p[..48]), "WAL prefix CRC32 mismatch");
            let kind = Kind::decode(word(&p, 4))?;
            let lsn = u64::from_le_bytes(p[24..32].try_into()?);
            let tx_id = u64::from_le_bytes(p[32..40].try_into()?);
            let id = PageId(word(&p, 40));
            let size = word(&p, 44) as usize;
            ensure!(size == kind.length(), "invalid WAL length");
            let offset = pos + PREFIX as u64;
            if self.length - offset < size as u64 + 4 {
                break;
            }
            let mut block = [0; PAGE_SIZE];
            let bytes = &mut block[..size];
            self.file.read_exact(bytes)?;
            let mut tail = [0; 4];
            self.file.read_exact(&mut tail)?;
            let crc = u32::from_le_bytes(tail);
            ensure!(
                extend_crc(word(&p, 48), bytes) == crc,
                "WAL payload CRC32 mismatch at LSN {lsn}"
            );
            ensure!(
                lsn > 0 && previous.is_none_or(|last| last.checked_add(1) == Some(lsn)),
                "WAL sequence gap"
            );
            previous = Some(lsn);
            pos = offset + size as u64 + 4;
            ensure!(
                (id.0 != 0) == (kind == Kind::PageWrite),
                "invalid WAL page ID"
            );
            if lsn <= self.base.checkpoint_lsn {
                continue;
            }
            ensure!(
                result.checkpoint_lsn.checked_add(1) == Some(lsn),
                "WAL does not follow checkpoint"
            );
            result.checkpoint_lsn = lsn;
            self.remember(Event {
                lsn,
                tx_id,
                kind,
                page_id: (id.0 != 0).then_some(id),
            });
            match kind {
                Kind::Begin => {
                    ensure!(active.is_none() && tx_id == lsn, "invalid WAL BEGIN");
                    active = Some(tx_id);
                }
                Kind::PageWrite => {
                    ensure!(active == Some(tx_id), "WAL page outside transaction");
                    ensure!(
                        staged
                            .insert(
                                id,
                                Location {
                                    offset,
                                    crc,
                                    seed: word(&p, 48),
                                    lsn
                                }
                            )
                            .is_none(),
                        "duplicate WAL page"
                    );
                }
                Kind::Commit => {
                    ensure!(active.take() == Some(tx_id), "unmatched WAL COMMIT");
                    let old = result.pages;
                    result.catalog = PageId(word(bytes, 0));
                    result.pages = word(bytes, 4);
                    result.free = PageId(word(bytes, 8));
                    result.validate()?;
                    ensure!(
                        (if result.pages < old {
                            //A shrinking transaction must replace every surviving page.
                            result.free.0 == 0 && staged.len() == (result.pages - 1) as usize
                        } else {
                            (result.pages - old) as usize <= staged.len()
                                && (old..result.pages).all(|i| staged.contains_key(&PageId(i)))
                        }) && staged.keys().all(|k| k.0 < result.pages),
                        "invalid WAL page coverage"
                    );
                    if result.pages < old {
                        pages.clear();
                    }
                    pages.extend(std::mem::take(&mut staged));
                }
                Kind::Rollback => {
                    ensure!(active.take() == Some(tx_id), "unmatched WAL ROLLBACK");
                    staged.clear();
                }
                Kind::Checkpoint => {
                    ensure!(active.is_none() && tx_id == 0, "invalid WAL checkpoint")
                }
            }
        }
        Ok((result, pages))
    }
    pub fn apply(&mut self, db: &mut File, header: &mut Header) -> Result<u64> {
        let history = std::mem::take(&mut self.events);
        let (next, pages) = self.scan()?;
        let size = db.metadata()?.len();
        ensure!(
            (u64::from(self.base.pages.min(next.pages)) * PAGE_SIZE as u64
                ..=u64::from(self.base.pages.max(next.pages)) * PAGE_SIZE as u64)
                .contains(&size),
            "invalid recovery file length"
        );
        ensure!(next.checkpoint_lsn >= self.lsn, "WAL lost a complete frame");
        if !history.is_empty() {
            self.events = history;
        }
        if next.checkpoint_lsn != self.base.checkpoint_lsn {
            for (id, &loc) in &pages {
                db.seek(SeekFrom::Start(id.offset()))?;
                db.write_all(&read_image(&mut self.file, loc)?)?;
            }
            //After a power interruption the still-durable WAL covers the
            //entire shorter image, even when the header has not caught up.
            if next.pages < self.base.pages {
                db.set_len(u64::from(next.pages) * PAGE_SIZE as u64)?;
            }
            db.sync_data()?;
            db.rewind()?;
            db.write_all(&next.encode())?;
            db.sync_all()?;
        }
        self.file.set_len(0)?;
        self.file.sync_all()?;
        *header = next;
        self.base = next;
        self.lsn = next.checkpoint_lsn;
        self.length = 0;
        self.committed.clear();
        Ok(pages.len() as u64)
    }
}

fn read_image(file: &mut File, loc: Location) -> Result<Page> {
    file.seek(SeekFrom::Start(loc.offset))?;
    let mut page = [0; PAGE_SIZE];
    file.read_exact(&mut page)?;
    ensure!(
        extend_crc(loc.seed, &page) == loc.crc,
        "WAL image CRC32 mismatch"
    );
    Ok(page)
}

#[cfg(test)]
mod tests {
    #[test]
    fn ieee_crc32_check_value() {
        assert_eq!(super::crc32(b"123456789"), 0xcbf43926);
    }
}
