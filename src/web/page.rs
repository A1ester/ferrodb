//! Decode the current page image for Studio without admitting it to the LRU.
use crate::btree::{Slotted, INLINE_LIMIT, MAX_ORDER};
use crate::storage::{BufferPool, Page, PageId, PAGE_SIZE};
use anyhow::{bail, ensure, Result};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct PageView {
    id: PageId,
    kind: &'static str,
    entries: usize,
    next: Option<u32>,
    used: usize,
    free: usize,
    dirty: bool,
    page_lsn: Option<u64>,
    bytes: Vec<u8>,
    fields: Vec<Field>,
}

#[derive(Serialize)]
struct Field {
    start: usize,
    end: usize,
    kind: &'static str,
    label: String,
}

struct Layout<'a> {
    page: &'a Page,
    pos: usize,
    fields: Vec<Field>,
}

impl Layout<'_> {
    //Ranges are adjacent and half-open. Validate every length before slicing.
    fn field(&mut self, n: usize, kind: &'static str, label: impl Into<String>) -> Result<()> {
        ensure!(
            n <= PAGE_SIZE - self.pos,
            "field exceeds page at byte {}",
            self.pos
        );
        if n > 0 {
            self.fields.push(Field {
                start: self.pos,
                end: self.pos + n,
                kind,
                label: label.into(),
            });
            self.pos += n;
        }
        Ok(())
    }

    fn word(&mut self, kind: &'static str, label: &str) -> Result<u32> {
        let start = self.pos;
        self.field(4, kind, label)?;
        Ok(u32::from_le_bytes(self.page[start..self.pos].try_into()?))
    }

    fn decode(&mut self, id: PageId) -> Result<(&'static str, usize, u32)> {
        if id.0 == 0 {
            for (n, name) in [
                (8, "Signature"),
                (4, "Format version"),
                (4, "Page size"),
                (4, "Catalog root"),
                (4, "Page count"),
                (4, "Free list head"),
                (16, "Database UUID"),
                (8, "Checkpoint LSN"),
                (4, "Header CRC32"),
            ] {
                self.field(n, "header", name)?;
            }
            return Ok(("Header", 0, 0));
        }
        self.field(4, "header", "Page signature")?;
        let tag = &self.page[..4];
        match tag {
            b"FREE" => Ok(("Free", 0, self.word("header", "Next free page")?)),
            b"CAT1" => {
                let next = self.word("header", "Next catalog page")?;
                let len = self.word("length", "Catalog fragment length")?;
                self.field(len as usize, "data", "Catalog fragment")?;
                Ok(("Catalog", 1, next))
            }
            b"BSL1" | b"BSI1" | b"BSO1" => {
                let count = u16::from_le_bytes(self.page[4..6].try_into()?) as usize;
                if tag == b"BSO1" {
                    self.field(2, "length", "Key fragment length")?;
                    self.field(2, "header", "Reserved")?;
                    let next = self.word("header", "Next key overflow page")?;
                    self.field(count, "key", "Composite key suffix")?;
                    return Ok(("Index overflow", 1, next));
                }
                let internal = tag == b"BSI1";
                let prefix = u16::from_le_bytes(self.page[6..8].try_into()?) as usize;
                self.field(2, "header", "Key count")?;
                self.field(2, "header", "Inline key limit")?;
                let next = if internal {
                    self.field(4, "header", "Leftmost child")?;
                    0
                } else {
                    self.word("header", "Next index leaf")?
                };
                for i in 0..count {
                    let n = self.word("length", "Composite key length")? as usize;
                    self.field(n.min(prefix), "key", format!("Composite key {i}"))?;
                    if n > prefix {
                        self.field(4, "data", "First key overflow page")?;
                    }
                    if internal {
                        self.field(4, "data", "Right child")?;
                    }
                }
                Ok((
                    if internal {
                        "Index internal"
                    } else {
                        "Index leaf"
                    },
                    count,
                    next,
                ))
            }
            b"BPL2" => {
                let leaf = Slotted::open(self.page, MAX_ORDER)?;
                let mut slots = Vec::with_capacity(leaf.count);
                leaf.visit(|slot| slots.push(slot))?;
                self.field(2, "header", "Slot count")?;
                self.field(2, "header", "Payload start")?;
                let next = self.word("header", "Next page")?;
                for (i, slot) in slots.iter().enumerate() {
                    self.field(8, "key", format!("Slot {i} · Primary key {}", slot.key))?;
                    if slot.external() {
                        self.field(
                            4,
                            "length",
                            format!(
                                "Overflow slot {i} · {} bytes · pointer at {}",
                                slot.len, slot.start
                            ),
                        )?;
                    } else {
                        self.field(2, "header", format!("Slot {i} · offset {}", slot.start))?;
                        self.field(2, "length", format!("Slot {i} · {} bytes", slot.len))?;
                    }
                }
                self.field(leaf.start - self.pos, "free", "Contiguous free space")?;
                for slot in slots.iter().filter(|slot| !slot.external()) {
                    self.field(slot.len, "data", format!("Record for key {}", slot.key))?;
                }
                for slot in slots.iter().rev().filter(|slot| slot.external()) {
                    self.field(
                        4,
                        "data",
                        format!("First overflow page for key {}", slot.key),
                    )?;
                }
                Ok(("Leaf", leaf.count, next))
            }
            b"BPL1" | b"BPI1" | b"BPO1" => {
                let count = u16::from_le_bytes(self.page[4..6].try_into()?) as usize;
                if tag == b"BPO1" {
                    self.field(2, "length", "Overflow fragment length")?;
                } else {
                    self.field(2, "header", "Key count")?;
                }
                self.field(2, "header", "Flags")?;
                if tag == b"BPI1" {
                    self.field(4, "header", "Leftmost child")?;
                    for i in 0..count {
                        self.field(8, "key", format!("Separator {i}"))?;
                        self.field(4, "data", "Right child")?;
                    }
                    return Ok(("Internal", count, 0));
                }
                let next = self.word("header", "Next page")?;
                if tag == b"BPO1" {
                    self.field(count, "data", "Overflow fragment")?;
                    return Ok(("Overflow", 1, next));
                }
                for i in 0..count {
                    self.field(8, "key", format!("Primary key {i}"))?;
                    let n = self.word("length", "Record length")? as usize;
                    if n > INLINE_LIMIT {
                        self.field(4, "data", "First overflow page")?;
                    } else {
                        self.field(n, "data", "Record body")?;
                    }
                }
                Ok(("Leaf", count, next))
            }
            _ => bail!("unknown signature on page {}", id.0),
        }
    }
}

pub(super) fn inspect(pool: &mut BufferPool, id: PageId) -> Result<PageView> {
    let bytes = pool.peek(id)?;
    let mut layout = Layout {
        page: &bytes,
        pos: 0,
        fields: Vec::new(),
    };
    let (kind, entries, link) = layout.decode(id)?;
    layout.field(PAGE_SIZE - layout.pos, "free", "Unused bytes")?;
    let free: usize = layout
        .fields
        .iter()
        .filter(|f| f.kind == "free")
        .map(|f| f.end - f.start)
        .sum();
    let used = PAGE_SIZE - free;
    Ok(PageView {
        id,
        kind,
        entries,
        next: (link != 0).then_some(link),
        used,
        free,
        dirty: pool.is_dirty(id),
        page_lsn: pool.page_lsn(id),
        bytes: bytes.to_vec(),
        fields: layout.fields,
    })
}
