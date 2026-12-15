use super::{pager::word, BufferPool, PageId, PAGE_SIZE};
use anyhow::{ensure, Result};
use std::collections::HashSet;

const PAYLOAD: usize = PAGE_SIZE - 12;

impl BufferPool {
    fn catalog_chain(&mut self, mut collect: impl FnMut(&[u8])) -> Result<Vec<PageId>> {
        let mut id = self.pager.header.catalog;
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        while id.0 != 0 {
            ensure!(seen.insert(id), "cycle in catalog chain");
            ids.push(id);
            let data = self.read(id)?;
            ensure!(&data[..4] == b"CAT1", "invalid catalog page");
            let size = word(&data, 8) as usize;
            ensure!(size <= PAYLOAD, "invalid catalog payload");
            collect(&data[12..12 + size]);
            id = PageId(word(&data, 4));
        }
        Ok(ids)
    }

    pub fn load_catalog(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.catalog_chain(|part| out.extend_from_slice(part))?;
        Ok(out)
    }

    pub fn save_catalog(&mut self, bytes: &[u8]) -> Result<()> {
        let mut ids = self.catalog_chain(|_| {})?;
        let count = bytes.len().div_ceil(PAYLOAD);
        while ids.len() < count {
            ids.push(self.allocate()?);
        }
        while ids.len() > count {
            self.free(ids.pop().unwrap())?;
        }
        for (i, chunk) in bytes.chunks(PAYLOAD).enumerate() {
            let mut data = [0; PAGE_SIZE];
            data[..4].copy_from_slice(b"CAT1");
            let next = ids.get(i + 1).copied().unwrap_or(PageId(0));
            data[4..8].copy_from_slice(&next.0.to_le_bytes());
            data[8..12].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            data[12..12 + chunk.len()].copy_from_slice(chunk);
            self.write(ids[i], data)?;
        }
        self.pager.header.catalog = ids.first().copied().unwrap_or(PageId(0));
        Ok(())
    }
}
