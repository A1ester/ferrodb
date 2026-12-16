//! BPL2 uses the same byte budget as legacy BPL1 even at maximum occupancy.
//! Directory entries grow up, payloads grow down. Repacking every rewritten
//! leaf coalesces all free bytes into a single gap without moving its PageId.

use super::page::{Entry, Leaf, Payload, HEADER, INLINE_LIMIT, MAX_VALUE_SIZE};
use super::MAX_ORDER;
use crate::storage::{Page, PageId, PAGE_SIZE};
use anyhow::{ensure, Result};
use std::cmp::Ordering;

pub(super) const MAGIC: &[u8; 4] = b"BPL2";
pub(super) const WIDTH: usize = 12;
const EXTERNAL: u32 = 1 << 31;
const LEN_MASK: u32 = (1 << 24) - 1;
const _: () = assert!(MAX_ORDER <= 128 && MAX_VALUE_SIZE == 1 << 24);

pub(crate) struct Slot {
    pub key: i64,
    pub start: usize,
    pub len: usize,
}

impl Slot {
    pub fn external(&self) -> bool {
        self.len > INLINE_LIMIT
    }

    fn payload(&self, page: &Page) -> Payload {
        if self.external() {
            Payload::External {
                length: self.len,
                first: PageId(word(page, self.start)),
            }
        } else {
            Payload::Local(page[self.start..self.start + self.len].to_vec())
        }
    }
}

fn word(page: &Page, offset: usize) -> u32 {
    u32::from_le_bytes(page[offset..offset + 4].try_into().unwrap())
}

pub(crate) struct Slotted<'a> {
    page: &'a Page,
    pub count: usize,
    pub start: usize,
}

impl<'a> Slotted<'a> {
    pub fn open(page: &'a Page, order: usize) -> Result<Self> {
        ensure!(&page[..4] == MAGIC, "invalid slotted leaf");
        let count = u16::from_le_bytes([page[4], page[5]]) as usize;
        let start = u16::from_le_bytes([page[6], page[7]]) as usize;
        ensure!(count < order.min(MAX_ORDER), "invalid slotted key count");
        ensure!(
            (HEADER + WIDTH * count..=PAGE_SIZE).contains(&start),
            "invalid slotted payload start"
        );
        Ok(Self { page, count, start })
    }

    fn key(&self, index: usize) -> i64 {
        let pos = HEADER + WIDTH * index;
        i64::from_le_bytes(self.page[pos..pos + 8].try_into().unwrap())
    }

    fn slot(&self, index: usize) -> Result<Slot> {
        let descriptor = word(self.page, HEADER + WIDTH * index + 8);
        let (start, len) = if descriptor & EXTERNAL != 0 {
            //Lengths 1..=16 MiB fit in 24 bits after subtracting one.
            //Seven more bits locate the overflow pointer in the tail array.
            let len = (descriptor & LEN_MASK) as usize + 1;
            let rank = ((descriptor & !EXTERNAL) >> 24) as usize;
            let start = PAGE_SIZE - (rank + 1) * 4;
            ensure!(
                rank <= index && len > INLINE_LIMIT && start >= self.start,
                "invalid external slot"
            );
            ensure!(word(self.page, start) != 0, "null overflow pointer");
            (start, len)
        } else {
            let start = (descriptor & 0xffff) as usize;
            let len = (descriptor >> 16) as usize;
            ensure!(
                len <= INLINE_LIMIT && start >= self.start && start + len <= PAGE_SIZE,
                "invalid inline slot"
            );
            (start, len)
        };
        Ok(Slot {
            key: self.key(index),
            start,
            len,
        })
    }

    //A point read only visits the binary search path and the selected cell.
    pub(super) fn lookup(&self, key: i64) -> Result<Option<Payload>> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.key(mid).cmp(&key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(Some(self.slot(mid)?.payload(self.page))),
            }
        }
        Ok(None)
    }

    //On a full traversal, check that every payload byte is owned exactly
    //once. Inline cells and the reverse array of pointers meet at the seam.
    pub fn visit(&self, mut f: impl FnMut(Slot)) -> Result<()> {
        let (mut front, mut back) = (self.start, PAGE_SIZE);
        let mut prev = None;
        for index in 0..self.count {
            let slot = self.slot(index)?;
            ensure!(prev.is_none_or(|v| v < slot.key), "unsorted slot keys");
            prev = Some(slot.key);
            if slot.external() {
                back -= 4;
                ensure!(slot.start == back, "out-of-order overflow slot");
            } else {
                ensure!(slot.start == front, "out-of-order inline slot");
                front += slot.len;
            }
            ensure!(front <= back, "overlapping slotted payloads");
            f(slot);
        }
        ensure!(front == back, "gap in slotted payloads");
        Ok(())
    }

    pub(super) fn decode(&self) -> Result<Leaf> {
        let mut entries = Vec::with_capacity(self.count);
        self.visit(|slot| {
            entries.push(Entry {
                key: slot.key,
                value: slot.payload(self.page),
            })
        })?;
        Ok(Leaf {
            entries,
            next: PageId(word(self.page, 8)),
        })
    }
}

pub(super) fn pack(leaf: &Leaf) -> Result<Page> {
    let count = leaf.entries.len();
    let used = leaf.bytes();
    ensure!(
        count < MAX_ORDER && used <= PAGE_SIZE - HEADER,
        "slotted leaf exceeds page capacity"
    );
    let mut page = [0; PAGE_SIZE];
    let mut front = PAGE_SIZE - (used - count * WIDTH);
    let mut pointers = 0;
    page[..4].copy_from_slice(MAGIC);
    page[4..6].copy_from_slice(&(count as u16).to_le_bytes());
    page[6..8].copy_from_slice(&(front as u16).to_le_bytes());
    page[8..12].copy_from_slice(&leaf.next.0.to_le_bytes());
    for (index, entry) in leaf.entries.iter().enumerate() {
        let pos = HEADER + WIDTH * index;
        page[pos..pos + 8].copy_from_slice(&entry.key.to_le_bytes());
        let descriptor = match &entry.value {
            Payload::Local(bytes) => {
                let offset = front;
                front += bytes.len();
                page[offset..front].copy_from_slice(bytes);
                (offset as u32) | ((bytes.len() as u32) << 16)
            }
            Payload::External { length, first } => {
                let rank = pointers;
                pointers += 1;
                let pos = PAGE_SIZE - pointers * 4;
                page[pos..pos + 4].copy_from_slice(&first.0.to_le_bytes());
                EXTERNAL | ((rank as u32) << 24) | (*length as u32 - 1)
            }
        };
        page[pos + 8..pos + WIDTH].copy_from_slice(&descriptor.to_le_bytes());
    }
    debug_assert_eq!(front, PAGE_SIZE - pointers * 4);
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn largest_external_length_and_pointer_round_trip() -> Result<()> {
        let leaf = Leaf {
            entries: vec![Entry {
                key: i64::MIN,
                value: Payload::External {
                    length: MAX_VALUE_SIZE,
                    first: PageId(u32::MAX),
                },
            }],
            next: PageId(0),
        };
        let page = pack(&leaf)?;
        assert_eq!(&page[20..24], &[255, 255, 255, 128]);
        let index = Slotted::open(&page, 4)?;
        assert!(matches!(
            index.lookup(i64::MIN)?,
            Some(Payload::External {
                length: MAX_VALUE_SIZE,
                first: PageId(u32::MAX)
            })
        ));
        assert!(index.lookup(i64::MAX)?.is_none());
        Ok(())
    }
}
