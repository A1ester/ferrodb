use super::{
    wal::{crc32, Wal},
    Page, PageId, Snapshot, PAGE_SIZE,
};
use anyhow::{ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"FERRODB\0";
const VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub catalog: PageId,
    pub pages: u32,
    pub free: PageId,
    pub db_uuid: [u8; 16],
    pub checkpoint_lsn: u64,
}

pub(super) fn word(page: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(page[offset..offset + 4].try_into().unwrap())
}

impl Header {
    fn new() -> Result<Self> {
        let mut db_uuid = [0; 16];
        getrandom::fill(&mut db_uuid).map_err(|e| anyhow::anyhow!("database identity: {e}"))?;
        Ok(Self {
            catalog: PageId(0),
            pages: 1,
            free: PageId(0),
            db_uuid,
            checkpoint_lsn: 0,
        })
    }

    pub(super) fn encode(self) -> Page {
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
        out[28..44].copy_from_slice(&self.db_uuid);
        out[44..52].copy_from_slice(&self.checkpoint_lsn.to_le_bytes());
        let crc = crc32(&out);
        out[52..56].copy_from_slice(&crc.to_le_bytes());
        out
    }

    fn decode(mut bytes: Page) -> Result<Self> {
        ensure!(&bytes[..8] == MAGIC, "invalid FerroDB file signature");
        let version = word(&bytes, 8);
        ensure!(version!=1,"FerroDB v1 file: close v0.1 after checkpoint, then run ferrodb --upgrade-v1 <file> to create a v2 copy");
        ensure!(version == VERSION, "unsupported storage version {version}");
        let expected = word(&bytes, 52);
        bytes[52..56].fill(0);
        ensure!(crc32(&bytes) == expected, "database header CRC32 mismatch");
        ensure!(word(&bytes, 12) == PAGE_SIZE as u32, "invalid page size");
        let header = Self {
            catalog: PageId(word(&bytes, 16)),
            pages: word(&bytes, 20),
            free: PageId(word(&bytes, 24)),
            db_uuid: bytes[28..44].try_into()?,
            checkpoint_lsn: u64::from_le_bytes(bytes[44..52].try_into()?),
        };
        header.validate()?;
        Ok(header)
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.catalog.0 < self.pages && self.free.0 < self.pages,
            "invalid header links"
        );
        Ok(())
    }
}

pub(super) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) enum Backing {
    Writer(File, Box<Wal>),
    Branch(Snapshot),
}

pub struct Pager {
    pub(super) backing: Backing,
    path: PathBuf,
    pub(super) header: Header,
}

impl Pager {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        ensure!(
            !sidecar(path, ".journal").try_exists()?,
            "v1 journal found: checkpoint with v0.1 before opening this file"
        );
        let log = sidecar(path, ".wal");
        let exists = path.try_exists()?;
        let orphan = log.try_exists()? && log.metadata()?.len() > 0;
        ensure!(
            exists || !orphan,
            "orphan WAL: restore the matching database first"
        );
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.try_lock()
            .context("database is locked by another connection")?;
        if file.metadata()?.len() == 0 {
            ensure!(!orphan, "WAL without a valid database header");
            file.write_all(&Header::new()?.encode())?;
            file.sync_all()?;
        }
        let mut bytes = [0; PAGE_SIZE];
        file.rewind()?;
        file.read_exact(&mut bytes)
            .context("truncated database header")?;
        let mut header = Header::decode(bytes)?;
        let mut wal = Wal::open(log, header)?;
        if wal.bytes() > 0 {
            wal.apply(&mut file, &mut header)?;
        }
        ensure!(
            file.metadata()?.len() == u64::from(header.pages) * PAGE_SIZE as u64,
            "database length does not match the header"
        );
        Ok(Self {
            backing: Backing::Writer(file, Box::new(wal)),
            path: path.to_owned(),
            header,
        })
    }

    //Format v1 used the same tree, catalog and free pages. Convert a closed
    //file into a new image without modifying or replacing the source.
    pub fn upgrade_v1(path: &Path, output: &Path) -> Result<()> {
        let mut input = File::open(path)?;
        input.try_lock().context("close the v1 database first")?;
        ensure!(
            !sidecar(path, ".journal").try_exists()? && !sidecar(path, ".wal").try_exists()?,
            "pending journal: checkpoint the v1 database first"
        );
        let mut bytes = [0; PAGE_SIZE];
        input.read_exact(&mut bytes)?;
        ensure!(
            &bytes[..8] == MAGIC
                && word(&bytes, 8) == 1
                && word(&bytes, 12) == PAGE_SIZE as u32
                && bytes[28..].iter().all(|b| *b == 0),
            "expected a v1 database"
        );
        let mut header = Header::new()?;
        header.catalog = PageId(word(&bytes, 16));
        header.pages = word(&bytes, 20);
        header.free = PageId(word(&bytes, 24));
        header.validate()?;
        ensure!(
            input.metadata()?.len() == u64::from(header.pages) * PAGE_SIZE as u64,
            "truncated v1 database"
        );
        let dir = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(&header.encode())?;
        std::io::copy(&mut input, &mut temp)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(output)?;
        Ok(())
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
    pub(super) fn branch(snap: &Snapshot) -> Self {
        Self {
            path: snap.path().to_owned(),
            header: snap.header(),
            backing: Backing::Branch(snap.clone()),
        }
    }
    pub(super) fn writer(&mut self) -> Result<&mut Wal> {
        match &mut self.backing {
            Backing::Writer(_, wal) => Ok(wal),
            Backing::Branch(_) => anyhow::bail!("a private snapshot cannot publish directly"),
        }
    }
    pub(super) fn checkpoint(&mut self) -> Result<u64> {
        let Backing::Writer(file, wal) = &mut self.backing else {
            return Ok(0);
        };
        if wal.bytes() == 0 {
            return Ok(0);
        }
        wal.checkpoint()?;
        wal.apply(file, &mut self.header)
    }
    pub(super) fn read(&mut self, id: PageId) -> Result<Page> {
        let (file, wal) = match &mut self.backing {
            Backing::Branch(snap) => return snap.read(id),
            Backing::Writer(file, wal) => (file, wal),
        };
        if let Some(page) = wal.read_page(id)? {
            return Ok(page);
        }
        let mut page = [0; PAGE_SIZE];
        file.seek(SeekFrom::Start(id.offset()))?;
        file.read_exact(&mut page)
            .with_context(|| format!("reading page {}", id.0))?;
        Ok(page)
    }
}
