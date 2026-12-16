//! Bounded intermediate rows, hash partitions and stable external merge.
//! Files have no persistent name. Closing the operator releases all scratch
//! handles on successful completion, early LIMIT, and error unwinding.
use super::catalog::{encode, Row, Scalar};
use super::QueryResult;
use anyhow::{ensure, Context, Result};
use bincode::Options;
use std::cmp::Ordering;
use std::collections::{hash_map::DefaultHasher, BinaryHeap};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::mem::size_of;

pub(super) fn weight(row: &Row) -> usize {
    let heap: usize = row
        .iter()
        .map(|v| {
            if let Scalar::Text(s) = v {
                s.capacity()
            } else {
                0
            }
        })
        .sum();
    //Charge vector growth, hash metadata, and a potential escaped key copy.
    128 + 2 * (size_of::<Row>() + row.capacity() * size_of::<Scalar>() + heap)
}

struct Tape(BufWriter<File>);

impl Tape {
    fn new(stats: &mut QueryResult) -> Result<Self> {
        let file = tempfile::tempfile().context("cannot open operator scratch file")?;
        stats.spill_files += 1;
        Ok(Self(BufWriter::new(file)))
    }
    fn write(&mut self, row: &Row, stats: &mut QueryResult) -> Result<()> {
        let bytes = encode(row)?;
        self.0.write_all(&(bytes.len() as u64).to_le_bytes())?;
        self.0.write_all(&bytes)?;
        stats.spill_bytes += 8 + bytes.len() as u64;
        Ok(())
    }
    fn boundary(&mut self, stats: &mut QueryResult) -> Result<()> {
        self.0.write_all(&[0; 8])?;
        stats.spill_bytes += 8;
        Ok(())
    }
    fn reader(self) -> Result<BufReader<File>> {
        let mut file = self.0.into_inner().map_err(|e| e.into_error())?;
        file.rewind()?;
        Ok(BufReader::new(file))
    }
}

fn read_item(r: &mut impl Read) -> Result<Option<Row>> {
    let mut size = [0; 8];
    r.read_exact(&mut size)?;
    let size = u64::from_le_bytes(size);
    if size == 0 {
        return Ok(None);
    }
    let mut record = r.take(size);
    let row = bincode::DefaultOptions::new()
        .with_limit(size)
        .deserialize_from(&mut record)?;
    ensure!(record.limit() == 0, "invalid scratch record length");
    Ok(Some(row))
}

//The physical row count and charged weight survive a transition to disk.
#[derive(Default)]
pub(super) struct Rows {
    pub count: usize,
    pub weight: usize,
    mem: Vec<Row>,
    tape: Option<Tape>,
}

impl Rows {
    pub fn push(&mut self, row: Row, cap: usize, stats: &mut QueryResult) -> Result<()> {
        self.weight = self.weight.saturating_add(weight(&row));
        if self.weight > cap && self.tape.is_none() {
            let mut tape = Tape::new(stats)?;
            for previous in std::mem::take(&mut self.mem) {
                tape.write(&previous, stats)?;
            }
            self.tape = Some(tape);
        }
        if let Some(tape) = self.tape.as_mut() {
            tape.write(&row, stats)?;
        } else {
            self.mem.push(row);
        }
        self.count += 1;
        Ok(())
    }
    pub fn stream(self) -> Result<impl Iterator<Item = Result<Row>>> {
        let mut tape = self.tape.map(Tape::reader).transpose()?;
        let mut mem = self.mem.into_iter();
        Ok((0..self.count).map(move |_| match &mut tape {
            Some(reader) => read_item(reader)?.context("premature scratch boundary"),
            None => mem.next().context("missing in-memory row"),
        }))
    }
    //Rewind a probe partition without keeping the file contents in memory.
    pub fn visit(&mut self, mut f: impl FnMut(&Row) -> Result<()>) -> Result<()> {
        if let Some(tape) = self.tape.as_mut() {
            tape.0.flush()?;
            let file = tape.0.get_mut();
            file.rewind()?;
            let mut reader = BufReader::new(file);
            for _ in 0..self.count {
                f(&read_item(&mut reader)?.context("unexpected probe partition boundary")?)?;
            }
        } else {
            for row in &self.mem {
                f(row)?;
            }
        }
        Ok(())
    }
    pub fn partition(
        self,
        parts: usize,
        mut key: impl FnMut(&Row) -> Option<Vec<u8>>,
        stats: &mut QueryResult,
    ) -> Result<Vec<Rows>> {
        let mut out: Vec<_> = (0..parts).map(|_| Rows::default()).collect();
        for row in self.stream()? {
            let row = row?;
            let mut hasher = DefaultHasher::new();
            key(&row).hash(&mut hasher);
            out[hasher.finish() as usize % parts].push(row, 0, stats)?;
        }
        Ok(out)
    }
}

pub(super) fn fanout(weight: usize, budget: usize) -> usize {
    if weight <= budget {
        1
    } else {
        weight.div_ceil(budget.max(1)).clamp(2, 16)
    }
}

fn compare(a: &Row, b: &Row, order: &[(usize, bool)]) -> Ordering {
    for &(i, desc) in order {
        let cmp = super::expr::order(&a[i], &b[i]);
        if !cmp.is_eq() {
            return if desc { cmp.reverse() } else { cmp };
        }
    }
    Ordering::Equal
}

struct Ranked<'a> {
    row: Row,
    order: &'a [(usize, bool)],
    position: usize,
    bytes: usize,
}
impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        compare(&self.row, &other.row, self.order).then_with(|| self.position.cmp(&other.position))
    }
}
impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Ranked<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Ranked<'_> {}

//Consecutive runs alternate tapes. Two input and two output files suffice
//regardless of the number of runs. Equal rows on the earlier tape win ties.
#[derive(Default)]
struct Runs {
    tapes: [Option<Tape>; 2],
    count: usize,
}
impl Runs {
    fn begin(&mut self, stats: &mut QueryResult) -> Result<&mut Tape> {
        let tape = &mut self.tapes[self.count % 2];
        self.count += 1;
        if tape.is_none() {
            *tape = Some(Tape::new(stats)?);
        }
        tape.as_mut().context("missing output tape")
    }
    fn flush(&mut self, heap: BinaryHeap<Ranked<'_>>, stats: &mut QueryResult) -> Result<()> {
        let tape = self.begin(stats)?;
        for record in heap.into_sorted_vec() {
            tape.write(&record.row, stats)?;
        }
        tape.boundary(stats)
    }
    fn pass(self, order: &[(usize, bool)], limit: usize, stats: &mut QueryResult) -> Result<Self> {
        let [first, second] = self.tapes;
        let mut a = first.context("missing first sort tape")?.reader()?;
        let mut b = second.context("missing second sort tape")?.reader()?;
        let mut out = Runs::default();
        for i in (0..self.count).step_by(2) {
            let tape = out.begin(stats)?;
            let mut left = read_item(&mut a)?;
            let mut right = if i + 1 == self.count {
                None
            } else {
                read_item(&mut b)?
            };
            let mut count = 0;
            while left.is_some() || right.is_some() {
                let take_left = match (&left, &right) {
                    (Some(l), Some(r)) => !compare(l, r, order).is_gt(),
                    _ => left.is_some(),
                };
                let (slot, reader) = if take_left {
                    (&mut left, &mut a)
                } else {
                    (&mut right, &mut b)
                };
                if count < limit {
                    tape.write(slot.as_ref().context("missing merge item")?, stats)?;
                    count += 1;
                }
                *slot = read_item(reader)?;
            }
            tape.boundary(stats)?;
        }
        Ok(out)
    }
}

pub(super) fn sort(
    rows: impl Iterator<Item = Result<Row>>,
    order: &[(usize, bool)],
    limit: Option<usize>,
    budget: usize,
    stats: &mut QueryResult,
) -> Result<impl Iterator<Item = Result<Row>>> {
    sort_rows(rows, order, limit, budget, stats)?.stream()
}

pub(super) fn sort_rows(
    rows: impl Iterator<Item = Result<Row>>,
    order: &[(usize, bool)],
    limit: Option<usize>,
    budget: usize,
    stats: &mut QueryResult,
) -> Result<Rows> {
    let limit = limit.unwrap_or(usize::MAX);
    if limit == 0 {
        return Ok(Rows::default());
    }
    let mut runs = Runs::default();
    let mut heap = BinaryHeap::<Ranked>::new();
    let mut retained = 0usize;
    let mut count = 0usize;
    for (position, item) in rows.enumerate() {
        let row = item?;
        count += 1;
        let bytes = weight(&row);
        let rank = Ranked {
            row,
            order,
            position,
            bytes,
        };
        if heap.len() == limit {
            let worst = heap.peek().context("empty Top-N heap")?;
            if &rank >= worst {
                continue;
            }
            retained -= worst.bytes;
            heap.pop();
        }
        if !heap.is_empty() && retained.saturating_add(bytes) > budget {
            runs.flush(std::mem::take(&mut heap), stats)?;
            retained = 0;
        }
        heap.push(rank);
        retained += bytes;
        if retained > budget {
            runs.flush(std::mem::take(&mut heap), stats)?;
            retained = 0;
        }
    }
    if runs.count == 0 {
        let mem = heap
            .into_sorted_vec()
            .into_iter()
            .map(|item| item.row)
            .collect::<Vec<_>>();
        return Ok(Rows {
            count: mem.len(),
            weight: retained,
            mem,
            tape: None,
        });
    }
    if !heap.is_empty() {
        runs.flush(heap, stats)?;
    }
    while runs.count > 1 {
        runs = runs.pass(order, limit, stats)?;
    }
    Ok(Rows {
        count: count.min(limit),
        weight: usize::MAX,
        mem: vec![],
        tape: runs.tapes[0].take(),
    })
}
