use super::{Page, PageId, PAGE_SIZE};
use anyhow::{ensure, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const MAGIC: &[u8; 8] = b"FERRODB\0";
const VERSION: u32 = 1;
const REDO_MAGIC: &[u8; 8] = b"FRDLOG01";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub catalog: PageId,
    pub pages: u32,
    pub free: PageId,
}

pub(super) fn word(page: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(page[offset..offset + 4].try_into().unwrap())
}

impl Header {
    fn encode(self) -> Page {
        let mut out = [0; PAGE_SIZE];
        out[..8].copy_from_slice(MAGIC);
        for (chunk, value) in out[8..].as_chunks_mut::<4>().0.iter_mut().zip([
            VERSION,
            PAGE_SIZE as u32,
            self.catalog.0,
            self.pages,
            self.free.0,
        ]) {
            chunk.copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    fn decode(bytes: &Page) -> Result<Self> {
        ensure!(&bytes[..8] == MAGIC, "invalid FerroDB file signature");
        ensure!(word(bytes, 8) == VERSION, "unsupported storage version");
        ensure!(word(bytes, 12) == PAGE_SIZE as u32, "invalid page size");
        let header = Self {
            catalog: PageId(word(bytes, 16)),
            pages: word(bytes, 20),
            free: PageId(word(bytes, 24)),
        };
        ensure!(
            header.catalog.0 < header.pages && header.free.0 < header.pages,
            "invalid header links"
        );
        Ok(header)
    }
}

pub struct Pager {
    file: File,
    path: PathBuf,
    log: PathBuf,
    pub(super) header: Header,
}

impl Pager {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.try_lock()
            .context("database is locked by another connection")?;
        let mut name = path.as_os_str().to_os_string();
        name.push(".journal");
        let log = PathBuf::from(name);
        if log.try_exists()? {
            Self::replay(&mut file, &log)?;
        }
        if file.metadata()?.len() == 0 {
            let header = Header {
                pages: 1,
                catalog: PageId(0),
                free: PageId(0),
            };
            file.write_all(&header.encode())?;
            file.sync_all()?;
        }
        let mut bytes = [0; PAGE_SIZE];
        file.rewind()?;
        file.read_exact(&mut bytes)
            .context("truncated database header")?;
        let header = Header::decode(&bytes)?;
        ensure!(
            file.metadata()?.len() == u64::from(header.pages) * PAGE_SIZE as u64,
            "database length does not match the header"
        );
        Ok(Self {
            file,
            path: path.to_owned(),
            log,
            header,
        })
    }

    pub fn header(&self) -> Header {
        self.header
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn directory(&self) -> &Path {
        self.path
            .parent()
            .filter(|x| !x.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    }

    pub(super) fn read(&mut self, id: PageId) -> Result<Page> {
        let mut page = [0; PAGE_SIZE];
        self.file.seek(SeekFrom::Start(id.offset()))?;
        self.file
            .read_exact(&mut page)
            .with_context(|| format!("reading page {}", id.0))?;
        Ok(page)
    }

    //Publish the complete delta atomically. The previous log stays valid until rename.
    pub(super) fn publish(
        &self,
        pages: impl Iterator<Item = Result<(PageId, Page)>>,
        count: usize,
    ) -> Result<()> {
        let mut temp = NamedTempFile::new_in(self.directory())?;
        {
            let mut w = BufWriter::new(temp.as_file_mut());
            w.write_all(REDO_MAGIC)?;
            w.write_all(&u32::try_from(count)?.to_le_bytes())?;
            w.write_all(&self.header.encode())?;
            for pair in pages {
                let (id, page) = pair?;
                w.write_all(&id.0.to_le_bytes())?;
                w.write_all(&page)?;
            }
            w.flush()?;
        }
        temp.as_file().sync_all()?;
        temp.persist(&self.log)?;
        Ok(())
    }

    pub(super) fn apply(&mut self) -> Result<u64> {
        Self::replay(&mut self.file, &self.log)
    }

    fn replay(file: &mut File, path: &Path) -> Result<u64> {
        let mut journal = BufReader::new(File::open(path)?);
        let mut lead = [0; 12];
        journal.read_exact(&mut lead)?;
        ensure!(&lead[..8] == REDO_MAGIC, "invalid recovery log");
        let count = u64::from(word(&lead, 8));
        ensure!(
            journal.get_ref().metadata()?.len()
                == 12 + PAGE_SIZE as u64 + count * (4 + PAGE_SIZE as u64),
            "incomplete recovery log"
        );
        let mut bytes = [0; PAGE_SIZE];
        journal.read_exact(&mut bytes)?;
        let header = Header::decode(&bytes)?;
        ensure!(
            count < u64::from(header.pages),
            "invalid recovery log page count"
        );
        //Validate all record addresses before changing any byte of the main file.
        let mut seen = std::collections::HashSet::new();
        let mut raw = [0; 4];
        for _ in 0..count {
            journal.read_exact(&mut raw)?;
            let id = PageId(u32::from_le_bytes(raw));
            ensure!(
                id.0 > 0 && id.0 < header.pages && seen.insert(id),
                "invalid or duplicate page in recovery log"
            );
            journal.read_exact(&mut bytes)?;
        }
        let old_pages = file.metadata()?.len() / PAGE_SIZE as u64;
        let total = u64::from(header.pages);
        ensure!(
            old_pages <= total && total - old_pages <= count,
            "invalid recovery file length"
        );
        ensure!(
            (old_pages.max(1)..total).all(|i| seen.contains(&PageId(i as u32))),
            "missing newly allocated page"
        );
        journal.seek(SeekFrom::Start(12 + PAGE_SIZE as u64))?;
        for _ in 0..count {
            journal.read_exact(&mut raw)?;
            let id = PageId(u32::from_le_bytes(raw));
            journal.read_exact(&mut bytes)?;
            file.seek(SeekFrom::Start(id.offset()))?;
            file.write_all(&bytes)?;
        }
        file.set_len(u64::from(header.pages) * PAGE_SIZE as u64)?;
        file.rewind()?;
        file.write_all(&header.encode())?;
        file.sync_all()?;
        drop(journal);
        fs::remove_file(path)?;
        Ok(count)
    }
}
